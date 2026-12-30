#![allow(missing_docs)]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omni_clients::HttpClient;
use omni_core::{Event, EventBus, OmniEvent};
use omni_plugin::{
    ModuleRuntime, NotificationDispatcher, PluginContext, PluginError, WebhookDispatcher,
    config_has_secret, deliver_webhook, is_sensitive_key, redact_config, redact_url, sign_payload,
    url_secrets, validate_subtitle_filename,
};
use omni_storage::{
    BuiltinModulePatch, BuiltinModuleRepo, CredentialVault, Database, MediaServerKind,
    MediaServerRepo, NewMediaServer, NewNotificationChannel, NewSite, NewWebhook,
    NotificationChannelRepo, NotificationKind, SiteRepo, SiteStatisticRepo, WebhookRecord,
    WebhookRepo,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-plugin-test-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

struct MockServer {
    base: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn count_path(&self, path: &str) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.target.split('?').next() == Some(path))
            .count()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_mock(responses: Vec<(u16, String)>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_clone = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break None,
                    Ok(read) => {
                        buffer.extend_from_slice(&chunk[..read]);
                        if let Some(position) =
                            buffer.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break Some(position + 4);
                        }
                    }
                    Err(_) => break None,
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let target = parts.next().unwrap_or_default().to_owned();
            let mut headers = Vec::new();
            let mut content_length = 0_usize;
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.trim().to_ascii_lowercase();
                    let value = value.trim().to_owned();
                    if name == "content-length" {
                        content_length = value.parse().unwrap_or(0);
                    }
                    headers.push((name, value));
                }
            }
            let mut body = buffer[header_end..].to_vec();
            while body.len() < content_length {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(read) => body.extend_from_slice(&chunk[..read]),
                    Err(_) => break,
                }
            }
            body.truncate(content_length);
            requests_clone
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(RecordedRequest {
                    method,
                    target,
                    headers,
                    body,
                });
            let (status, response_body) = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or_else(|| (200, "{}".to_owned()));
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    MockServer {
        base: format!("http://{addr}"),
        requests,
        handle,
    }
}

async fn wait_until<F>(timeout: Duration, condition: F) -> bool
where
    F: Fn() -> bool,
{
    let started = Instant::now();
    loop {
        if condition() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct TestEnv {
    ctx: PluginContext,
    db: Database,
    dir: TempDir,
}

async fn test_env(label: &str, allow_private_network: bool) -> TestEnv {
    let dir = TempDir::new(label);
    let db_path = dir.path.join("omnipilot.db");
    let db = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database");
    let vault =
        CredentialVault::from_master_key(b"0123456789abcdef0123456789abcdef").expect("vault");
    let pool = db.pool().clone();
    let modules = BuiltinModuleRepo::new(pool.clone(), vault.clone());
    let notifications = NotificationChannelRepo::new(pool.clone(), vault.clone());
    let webhooks = WebhookRepo::new(pool.clone(), vault.clone());
    let sites = SiteRepo::new(pool.clone(), vault.clone());
    let site_stats = SiteStatisticRepo::new(pool.clone());
    let media_servers = MediaServerRepo::new(pool, vault);
    let ctx = PluginContext::new(
        HttpClient::new(8, 4).expect("http client"),
        EventBus::default(),
        modules,
        notifications,
        webhooks,
        sites,
        site_stats,
        media_servers,
    )
    .with_allow_private_network_for_tests(allow_private_network);
    ctx.modules
        .ensure_defaults()
        .await
        .expect("module defaults");
    TestEnv { ctx, db, dir }
}

fn new_site(base: &str) -> NewSite {
    NewSite {
        name: "Mock Site".to_owned(),
        domain: "127.0.0.1".to_owned(),
        url: base.to_owned(),
        priority: 1,
        rss: None,
        cookie: Some("cookie-secret".to_owned()),
        ua: Some("OmniPilotTest/1.0".to_owned()),
        apikey: Some("api-secret".to_owned()),
        token: Some("token-secret".to_owned()),
        filter: None,
        note: None,
        limit_interval: None,
        limit_count: None,
        limit_seconds: None,
        timeout: 5,
        is_active: true,
    }
}

#[tokio::test]
async fn defaults_are_disabled_encrypted_and_shutdown_is_bounded() {
    let env = test_env("defaults", false).await;
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    let modules = env.ctx.modules.list_all().await.expect("modules");
    let ids: Vec<&str> = modules.iter().map(|module| module.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "site_checkin",
            "site_stats_sync",
            "notifications",
            "media_refresh",
            "subtitle_fetch"
        ]
    );
    assert!(modules.iter().all(|module| !module.enabled));
    assert!(modules.iter().all(|module| module.last_run_at.is_none()));
    assert_eq!(runtime.active_task_count().await, 0);

    let secret = "module-secret-value";
    let updated = env
        .ctx
        .modules
        .update(
            "site_checkin",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({"path": "/checkin", "body": secret})),
                interval_secs: Some(1),
            },
        )
        .await
        .expect("update")
        .expect("module exists");
    assert_eq!(updated.interval_secs, 300);
    assert_eq!(updated.config["body"], secret);
    assert!(!format!("{updated:?}").contains(secret));
    let raw_config: String =
        sqlx::query_scalar("SELECT config_json FROM builtin_modules WHERE id = ?")
            .bind("site_checkin")
            .fetch_one(env.db.pool())
            .await
            .expect("raw config");
    assert!(!raw_config.contains(secret));
    assert!(raw_config.starts_with("enc:v1:"));

    let outcome = runtime
        .run_now("notifications")
        .await
        .expect("run notifications");
    assert_eq!(outcome.status, "ok");
    assert!(outcome.summary.contains("\"ok\":0"));
    assert!(runtime.run_now("does_not_exist").await.is_err());

    runtime.shutdown().await;
    assert!(runtime.is_shutdown());
    assert_eq!(runtime.active_task_count().await, 0);
    // 停机后再次 reload 不重新启动任务。
    runtime.reload().await.expect("reload after shutdown");
    assert_eq!(runtime.active_task_count().await, 0);
}

#[tokio::test]
async fn notification_dispatchers_cover_four_kinds_and_redact_failures() {
    let env = test_env("notifications", true).await;
    let mock = spawn_mock(Vec::new()).await;
    let configs = [
        (
            "telegram",
            NotificationKind::Telegram,
            json!({"bot_token": "tg-secret", "chat_id": "42", "base_url": mock.base}),
        ),
        (
            "wecom",
            NotificationKind::Wecom,
            json!({"key": "wc-secret", "base_url": mock.base}),
        ),
        (
            "bark",
            NotificationKind::Bark,
            json!({"device_key": "bark-secret", "base_url": mock.base}),
        ),
        (
            "webhook",
            NotificationKind::Webhook,
            json!({"url": format!("{}/notify", mock.base), "secret": "notify-secret"}),
        ),
    ];
    let mut records = Vec::new();
    for (name, kind, config) in configs {
        let record = env
            .ctx
            .notifications
            .create(&NewNotificationChannel {
                name: name.to_owned(),
                kind,
                config,
                events: Vec::new(),
                enabled: true,
            })
            .await
            .expect("create channel");
        records.push(record);
    }
    let dispatcher = NotificationDispatcher::new(env.ctx.clone());
    for record in &records {
        dispatcher
            .send_test(record)
            .await
            .unwrap_or_else(|error| panic!("send_test {} failed: {error}", record.name));
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests
            .iter()
            .any(|request| request.target == "/bottg-secret/sendMessage")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.target == "/cgi-bin/webhook/send?key=wc-secret")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.target == "/bark-secret")
    );
    let webhook_request = requests
        .iter()
        .find(|request| request.target == "/notify")
        .expect("webhook notification");
    let signature = webhook_request
        .header("x-omnipilot-signature")
        .expect("signature header");
    assert_eq!(
        signature,
        sign_payload("notify-secret", &webhook_request.body)
    );
    let payload: Value = serde_json::from_slice(&webhook_request.body).expect("payload");
    assert_eq!(payload["event"], "test");
    for request in &requests {
        let body = request.body_text();
        assert!(!body.contains("tg-secret"));
        assert!(!body.contains("wc-secret"));
        assert!(!body.contains("bark-secret"));
        assert!(!body.contains("notify-secret"));
    }

    let failing_mock = spawn_mock(vec![(500, "bad fail-secret".to_owned())]).await;
    let failing = env
        .ctx
        .notifications
        .create(&NewNotificationChannel {
            name: "failing".to_owned(),
            kind: NotificationKind::Telegram,
            config: json!({
                "bot_token": "fail-secret",
                "chat_id": "42",
                "base_url": failing_mock.base
            }),
            events: Vec::new(),
            enabled: true,
        })
        .await
        .expect("create failing channel");
    let error = dispatcher
        .send_test(&failing)
        .await
        .expect_err("upstream failure");
    assert!(!error.contains("fail-secret"));
    assert!(error.contains("500"));
}

#[tokio::test]
async fn notification_listener_filters_events_and_stops_on_shutdown() {
    let env = test_env("notification-listener", true).await;
    let mock = spawn_mock(Vec::new()).await;
    let channel = env
        .ctx
        .notifications
        .create(&NewNotificationChannel {
            name: "transfer-hook".to_owned(),
            kind: NotificationKind::Webhook,
            config: json!({"url": format!("{}/hook", mock.base)}),
            events: vec!["transfer_completed".to_owned()],
            enabled: true,
        })
        .await
        .expect("create channel");
    assert_eq!(channel.events, vec!["transfer_completed".to_owned()]);
    env.ctx
        .modules
        .update(
            "notifications",
            &BuiltinModulePatch {
                enabled: Some(true),
                config: None,
                interval_secs: None,
            },
        )
        .await
        .expect("enable notifications");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    assert_eq!(runtime.active_task_count().await, 5);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        runtime.active_task_count().await,
        5,
        "listener plus four worker tasks must be tracked"
    );
    env.ctx.events.publish(Event::new(
        OmniEvent::TransferCompleted,
        json!({"transfer_id": 7}),
    ));
    assert!(
        wait_until(Duration::from_secs(2), || mock.count_path("/hook") == 1).await,
        "expected one notification"
    );
    env.ctx
        .events
        .publish(Event::settings_updated("music.theaudiodb_api_key"));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(mock.count_path("/hook"), 1);
    runtime.shutdown().await;
    assert!(runtime.is_shutdown());
    assert_eq!(runtime.active_task_count().await, 0);
}

fn manual_webhook(base: &str, secret: &str) -> WebhookRecord {
    WebhookRecord {
        id: 1,
        name: "manual".to_owned(),
        url: base.to_owned(),
        secret: Some(secret.to_owned()),
        events: Vec::new(),
        enabled: true,
        timeout_secs: 1,
        created_at: 0,
        updated_at: 0,
    }
}

#[tokio::test]
async fn webhook_signature_retries_and_ssrf_default_block() {
    let env = test_env("webhook", false).await;
    let mock = spawn_mock(vec![
        (500, "fail".to_owned()),
        (500, "fail".to_owned()),
        (200, "ok".to_owned()),
    ])
    .await;
    let record = manual_webhook(&mock.base, "wh-secret");
    let blocked = deliver_webhook(
        &env.ctx,
        &record,
        "transfer_completed",
        &json!({"transfer_id": 9}),
    )
    .await;
    assert!(!blocked.ok);
    assert_eq!(blocked.attempts, 3);
    assert_eq!(
        mock.request_count(),
        0,
        "loopback must be blocked by default"
    );

    let stored = env
        .ctx
        .webhooks
        .create(&NewWebhook {
            name: "bad-scheme".to_owned(),
            url: "ftp://example.com/hook".to_owned(),
            secret: None,
            events: Vec::new(),
            enabled: true,
            timeout_secs: 5,
        })
        .await;
    assert!(
        stored.is_err(),
        "storage must reject non-http(s) webhook URLs"
    );

    env.ctx.set_allow_private_network_for_tests(true);
    let delivered = deliver_webhook(
        &env.ctx,
        &record,
        "transfer_completed",
        &json!({"transfer_id": 9}),
    )
    .await;
    assert!(delivered.ok, "{}", delivered.message);
    assert_eq!(delivered.attempts, 3);
    assert_eq!(delivered.status, Some(200));
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.header("x-omnipilot-event"),
            Some("transfer_completed")
        );
        assert!(
            request
                .header("x-omnipilot-timestamp")
                .and_then(|value| value.parse::<u64>().ok())
                .is_some()
        );
        assert_eq!(
            request.header("x-omnipilot-signature"),
            Some(sign_payload("wh-secret", &request.body).as_str())
        );
        let payload: Value = serde_json::from_slice(&request.body).expect("payload");
        assert_eq!(payload["event"], "transfer_completed");
        assert_eq!(payload["data"]["transfer_id"], 9);
        assert!(!request.body_text().contains("wh-secret"));
    }

    let exhausted_mock = spawn_mock(vec![
        (500, "fail".to_owned()),
        (500, "fail".to_owned()),
        (500, "fail".to_owned()),
    ])
    .await;
    let exhausted = deliver_webhook(
        &env.ctx,
        &manual_webhook(&exhausted_mock.base, "wh-secret"),
        "test",
        &json!({"x": 1}),
    )
    .await;
    assert!(!exhausted.ok);
    assert_eq!(exhausted.attempts, 3);
    assert_eq!(exhausted.status, Some(500));
    assert_eq!(exhausted_mock.request_count(), 3);

    // 分发器测试入口也走同一套签名与重试路径。
    let dispatcher = WebhookDispatcher::new(env.ctx.clone());
    let test_mock = spawn_mock(Vec::new()).await;
    let result = dispatcher
        .send_test(&manual_webhook(&test_mock.base, "test-secret"))
        .await;
    assert!(result.ok, "{}", result.message);
    let requests = test_mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-omnipilot-event"), Some("test"));
    assert_eq!(
        requests[0].header("x-omnipilot-signature"),
        Some(sign_payload("test-secret", &requests[0].body).as_str())
    );
}

#[tokio::test]
async fn subtitle_fetch_checks_extension_target_and_ssrf() {
    let env = test_env("subtitles", false).await;
    let srt = "1\n00:00:01,000 --> 00:00:02,000\nHello\n";
    let mock = spawn_mock(vec![(200, srt.to_owned())]).await;
    let target_dir = env.dir.path.join("subs");
    std::fs::create_dir_all(&target_dir).expect("subs dir");

    assert_eq!(
        validate_subtitle_filename("movie.SRT").expect("valid name"),
        "movie.srt"
    );
    assert!(validate_subtitle_filename("../escape.srt").is_err());
    assert!(validate_subtitle_filename("evil.sh").is_err());
    assert!(validate_subtitle_filename("nested/a.srt").is_err());
    assert!(validate_subtitle_filename(".srt").is_err());

    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": target_dir.to_string_lossy(),
                    "items": [{
                        "url": format!("{}/a.srt", mock.base),
                        "filename": "a.srt"
                    }]
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure subtitle_fetch");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    let blocked = runtime
        .run_now("subtitle_fetch")
        .await
        .expect("run blocked");
    assert_eq!(blocked.status, "error");
    assert!(!target_dir.join("a.srt").exists());
    assert_eq!(mock.request_count(), 0);

    env.ctx.set_allow_private_network_for_tests(true);
    let saved = runtime.run_now("subtitle_fetch").await.expect("run saved");
    assert_eq!(saved.status, "ok", "{}", saved.summary);
    assert_eq!(
        std::fs::read_to_string(target_dir.join("a.srt")).expect("subtitle file"),
        srt
    );
    assert_eq!(mock.request_count(), 1);

    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": target_dir.to_string_lossy(),
                    "url": format!("{}/a.srt", mock.base),
                    "filename": "../escape.srt"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure traversal");
    let traversal = runtime
        .run_now("subtitle_fetch")
        .await
        .expect("run traversal");
    assert_eq!(traversal.status, "error");
    assert!(!env.dir.path.join("escape.srt").exists());

    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": target_dir.to_string_lossy(),
                    "url": format!("{}/a.srt", mock.base),
                    "filename": "evil.sh"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure extension");
    let extension = runtime
        .run_now("subtitle_fetch")
        .await
        .expect("run extension");
    assert_eq!(extension.status, "error");

    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": target_dir.to_string_lossy(),
                    "url": format!("{}/download", mock.base),
                    "filename": "a.srt"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure extensionless url");
    let extensionless = runtime
        .run_now("subtitle_fetch")
        .await
        .expect("run extensionless");
    assert_eq!(extensionless.status, "error");

    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": "relative/path",
                    "url": format!("{}/a.srt", mock.base),
                    "filename": "a.srt"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure relative dir");
    let relative = runtime
        .run_now("subtitle_fetch")
        .await
        .expect("run relative");
    assert_eq!(relative.status, "error");

    runtime.shutdown().await;
    assert_eq!(runtime.active_task_count().await, 0);
}

#[tokio::test]
async fn site_checkin_media_refresh_debounce_and_graceful_shutdown() {
    let env = test_env("modules", true).await;
    let mock = spawn_mock(Vec::new()).await;
    let site = env
        .ctx
        .sites
        .create(&new_site(&mock.base))
        .await
        .expect("create site");
    env.ctx
        .modules
        .update(
            "site_checkin",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "path": "/checkin",
                    "method": "POST",
                    "body": "x=1"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure site_checkin");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    let checkin = runtime.run_now("site_checkin").await.expect("run checkin");
    assert_eq!(checkin.status, "ok", "{}", checkin.summary);
    assert!(checkin.summary.contains("\"total\":1"));
    assert!(checkin.summary.contains("\"ok\":1"));
    assert!(!checkin.summary.contains("cookie-secret"));
    assert!(!checkin.summary.contains("api-secret"));
    let checkin_request = mock
        .requests()
        .into_iter()
        .find(|request| request.target == "/checkin")
        .expect("checkin request");
    assert_eq!(checkin_request.method, "POST");
    assert_eq!(checkin_request.body_text(), "x=1");
    assert_eq!(checkin_request.header("cookie"), Some("cookie-secret"));
    assert_eq!(checkin_request.header("x-api-key"), Some("api-secret"));
    assert_eq!(
        checkin_request.header("authorization"),
        Some("Bearer token-secret")
    );
    let _ = site.id;

    let stats = runtime.run_now("site_stats_sync").await.expect("run stats");
    assert_eq!(stats.status, "ok", "{}", stats.summary);

    let server = env
        .ctx
        .media_servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: mock.base.clone(),
            api_key: Some("ms-secret".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("create media server");
    env.ctx
        .modules
        .update(
            "media_refresh",
            &BuiltinModulePatch {
                enabled: Some(true),
                config: Some(json!({
                    "debounce_ms": 150,
                    "server_ids": [server.id]
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure media_refresh");
    runtime.reload().await.expect("reload");
    assert_eq!(runtime.active_task_count().await, 1);
    tokio::time::sleep(Duration::from_millis(60)).await;

    for transfer_id in 1..=3 {
        env.ctx.events.publish(Event::new(
            OmniEvent::TransferCompleted,
            json!({"transfer_id": transfer_id}),
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        wait_until(Duration::from_secs(2), || {
            mock.count_path("/Library/Refresh") == 1
        })
        .await,
        "debounced refresh did not fire"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        mock.count_path("/Library/Refresh"),
        1,
        "three events should merge into one refresh"
    );

    env.ctx
        .events
        .publish(Event::settings_updated("music.theaudiodb_api_key"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mock.count_path("/Library/Refresh"), 1);

    let manual = runtime
        .run_now("media_refresh")
        .await
        .expect("manual refresh");
    assert_eq!(manual.status, "ok", "{}", manual.summary);
    assert_eq!(mock.count_path("/Library/Refresh"), 2);

    runtime.shutdown().await;
    assert!(runtime.is_shutdown());
    assert_eq!(runtime.active_task_count().await, 0);
    env.ctx.events.publish(Event::new(
        OmniEvent::TransferCompleted,
        json!({"transfer_id": 4}),
    ));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(mock.count_path("/Library/Refresh"), 2);
}

#[test]
fn config_and_url_redaction_covers_path_tokens_userinfo_and_sensitive_keys() {
    let raw_url = "https://user:pw-secret@api.example.com/bot123:path-secret/send?token=query-secret&chat_id=1#frag-secret";
    let config = json!({
        "url": raw_url,
        "headers": {"Authorization": "Bearer header-secret"},
        "body": "body-secret",
        "device_key": "bark-device-secret",
        "passkey": "pass-secret",
        "access-key": "access-secret",
        "signing_key": "sign-secret",
        "api_key": "api-secret",
        "safe": "visible"
    });
    assert!(config_has_secret(&config));
    let redacted = redact_config(&config);
    let text = serde_json::to_string(&redacted).expect("redacted config");
    for secret in [
        "user:pw-secret",
        "bot123:path-secret",
        "path-secret",
        "query-secret",
        "frag-secret",
        "header-secret",
        "body-secret",
        "bark-device-secret",
        "pass-secret",
        "access-secret",
        "sign-secret",
        "api-secret",
    ] {
        assert!(!text.contains(secret), "leaked {secret} in {text}");
    }
    assert_eq!(redacted["safe"], "visible");
    assert_eq!(redacted["device_key"], "[REDACTED]");
    assert!(text.contains("https://api.example.com/"), "{text}");

    let parsed = url::Url::parse(raw_url).expect("url");
    let secrets = url_secrets(&parsed);
    for expected in [
        "user",
        "pw-secret",
        "bot123:path-secret",
        "query-secret",
        "frag-secret",
    ] {
        assert!(
            secrets.iter().any(|value| value == expected),
            "missing secret {expected}: {secrets:?}"
        );
    }
    let redacted_url = redact_url(raw_url);
    for secret in [
        "user",
        "pw-secret",
        "bot123",
        "path-secret",
        "query-secret",
        "frag-secret",
    ] {
        assert!(
            !redacted_url.contains(secret),
            "leaked {secret} in {redacted_url}"
        );
    }
    assert!(redacted_url.contains("token="), "{redacted_url}");
}

#[test]
fn config_redaction_keeps_defense_in_depth_substring_keys_and_private_flag() {
    let config = json!({
        "clientsecret": "client-secret",
        "mytoken": "my-token",
        "csrftoken": "csrf-token",
        "cookiecloud": "cookie-cloud",
        "dbpassword": "db-password",
        "myauthkey": "my-authkey",
        "servicecredential": "service-credential",
        "requestHeaders": "Bearer header-secret",
        "responseBody": "body-secret",
        "token_count": 42,
        "secretCount": 7,
        "credential_count": 9,
        "mytoken_count": 11,
        "private": true,
        "safe": "visible"
    });
    assert!(config_has_secret(&config));
    let redacted = redact_config(&config);
    let text = serde_json::to_string(&redacted).expect("redacted config");
    for key in [
        "clientsecret",
        "mytoken",
        "csrftoken",
        "cookiecloud",
        "dbpassword",
        "myauthkey",
        "servicecredential",
        "requestHeaders",
        "responseBody",
    ] {
        assert_eq!(redacted[key], "[REDACTED]", "{key} must be redacted");
    }
    for secret in [
        "client-secret",
        "my-token",
        "csrf-token",
        "cookie-cloud",
        "db-password",
        "my-authkey",
        "service-credential",
        "header-secret",
        "body-secret",
    ] {
        assert!(!text.contains(secret), "leaked {secret} in {text}");
    }
    assert_eq!(redacted["private"], true);
    assert_eq!(redacted["token_count"], 42);
    assert_eq!(redacted["secretCount"], 7);
    assert_eq!(redacted["credential_count"], 9);
    assert_eq!(redacted["mytoken_count"], 11);
    assert_eq!(redacted["safe"], "visible");
}

#[test]
fn plugin_sensitive_key_reuses_core_substring_roots_without_short_word_false_positives() {
    for key in [
        "mytoken",
        "clientsecret",
        "dbpassword",
        "csrftoken",
        "cookiecloud",
        "myauthkey",
        "servicecredential",
    ] {
        assert!(is_sensitive_key(key), "{key} must be sensitive");
    }
    for key in [
        "monkey",
        "keyboard",
        "author",
        "bypass",
        "design",
        "assign",
        "opinion",
        "somebody",
        "secretary",
        "tokenizer",
        "secretive",
        "cookiecutter",
        "token_count",
        "secretCount",
        "keyCount",
        "TOKENCOUNT",
        "mytoken_count",
    ] {
        assert!(!is_sensitive_key(key), "{key} must stay visible");
    }
}

#[test]
fn config_redaction_and_has_secret_distinguish_private_flags_from_payloads() {
    let flags = json!({
        "private": true,
        "isPrivate": false,
        "nested": {"private_data": false},
        "safe": "visible"
    });
    assert!(!config_has_secret(&flags));
    assert_eq!(redact_config(&flags), flags);

    for flag in [true, false] {
        let credential_flag = json!({"private_key": flag});
        assert!(
            config_has_secret(&credential_flag),
            "private_key boolean must be sensitive"
        );
        assert_eq!(
            redact_config(&credential_flag),
            json!({"private_key": omni_core::REDACTED})
        );
    }

    let secret = json!({
        "private": "SECRET",
        "isPrivate": true,
        "private_data": {"nested": "SECRET"},
        "private_list": ["SECRET"]
    });
    assert!(config_has_secret(&secret));
    let redacted = redact_config(&secret);
    assert_eq!(redacted["private"], omni_core::REDACTED);
    assert_eq!(redacted["isPrivate"], true);
    assert_eq!(redacted["private_data"], omni_core::REDACTED);
    assert_eq!(redacted["private_list"], omni_core::REDACTED);
    let text = serde_json::to_string(&redacted).expect("redacted config");
    assert!(!text.contains("SECRET"), "leaked SECRET: {text}");

    assert!(!config_has_secret(&json!({"private": ""})));
}

#[tokio::test]
async fn bark_and_invalid_config_errors_never_echo_device_keys_or_raw_json() {
    let env = test_env("bark-errors", true).await;
    let failing = spawn_mock(vec![(
        500,
        "echo bark-device-secret pass-secret-key".to_owned(),
    )])
    .await;
    let channel = env
        .ctx
        .notifications
        .create(&NewNotificationChannel {
            name: "failing-bark".to_owned(),
            kind: NotificationKind::Bark,
            config: json!({
                "device_key": "bark-device-secret",
                "url": format!("{}/pass-secret-key/push", failing.base)
            }),
            events: Vec::new(),
            enabled: true,
        })
        .await
        .expect("create bark channel");
    let error = NotificationDispatcher::new(env.ctx.clone())
        .send_test(&channel)
        .await
        .expect_err("bark failure");
    assert!(!error.contains("bark-device-secret"), "{error}");
    assert!(!error.contains("pass-secret-key"), "{error}");
    assert!(error.contains("500"), "{error}");

    let secret_fragment = "config-secret-fragment";
    env.ctx
        .modules
        .update(
            "site_checkin",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "path": {"bad": secret_fragment},
                    "cookie": secret_fragment
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure invalid module config");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    let outcome = runtime.run_now("site_checkin").await.expect("run invalid");
    assert_eq!(outcome.status, "error");
    assert!(
        !outcome.summary.contains(secret_fragment),
        "{}",
        outcome.summary
    );
    assert!(
        outcome.summary.contains("invalid module config"),
        "{}",
        outcome.summary
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn media_refresh_compensates_after_broadcast_lag() {
    let mut env = test_env("media-lag", true).await;
    env.ctx.events = EventBus::new(8);
    let mock = spawn_mock(Vec::new()).await;
    let server = env
        .ctx
        .media_servers
        .create(&NewMediaServer {
            name: "Lag Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: mock.base.clone(),
            api_key: Some("ms-secret".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("create media server");
    env.ctx
        .modules
        .update(
            "media_refresh",
            &BuiltinModulePatch {
                enabled: Some(true),
                config: Some(json!({
                    "debounce_ms": 80,
                    "server_ids": [server.id]
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure media_refresh");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    tokio::time::sleep(Duration::from_millis(40)).await;
    // 同步灌入远超广播容量的无关事件，强制监听器观察到 Lagged，且没有任何
    // TransferCompleted 事件被正常投递；保守补偿仍必须触发一次刷新。
    for index in 0..64 {
        env.ctx
            .events
            .publish(Event::settings_updated(format!("unrelated.key.{index}")));
    }
    assert!(
        wait_until(Duration::from_secs(2), || {
            mock.count_path("/Library/Refresh") >= 1
        })
        .await,
        "lagged media_refresh listener must schedule a compensating refresh"
    );
    runtime.shutdown().await;
    assert_eq!(runtime.active_task_count().await, 0);
}

#[tokio::test]
async fn subtitle_validation_and_atomic_write_never_overwrite_or_leave_temps() {
    for reserved in [
        "CON.txt.srt",
        "con.srt",
        "PRN.ass",
        "AUX.srt",
        "NUL.vtt",
        "COM1.srt",
        "LPT9.ass",
        "bad|name.srt",
        "a\u{0000}.srt",
    ] {
        assert!(
            validate_subtitle_filename(reserved).is_err(),
            "must reject {reserved:?}"
        );
    }
    let too_long = format!("{}.srt", "a".repeat(252));
    assert!(validate_subtitle_filename(&too_long).is_err());
    let max_len = format!("{}.srt", "a".repeat(251));
    assert_eq!(max_len.len(), 255);
    assert_eq!(
        validate_subtitle_filename(&max_len).expect("255 bytes is NAME_MAX"),
        max_len
    );

    let env = test_env("subtitle-atomic", true).await;
    let srt = "1\n00:00:01,000 --> 00:00:02,000\nHello\n";
    let mock = spawn_mock(vec![(200, srt.to_owned()), (200, srt.to_owned())]).await;
    let target_dir = env.dir.path.join("subs");
    std::fs::create_dir_all(&target_dir).expect("subs dir");
    let existing = target_dir.join("keep.srt");
    std::fs::write(&existing, "original-subtitle").expect("seed existing");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": target_dir.to_string_lossy(),
                    "url": format!("{}/a.srt", mock.base),
                    "filename": "keep.srt"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure overwrite attempt");
    let overwrite = runtime
        .run_now("subtitle_fetch")
        .await
        .expect("run overwrite");
    assert_eq!(overwrite.status, "error");
    assert_eq!(
        std::fs::read_to_string(&existing).expect("existing readable"),
        "original-subtitle"
    );
    assert!(
        std::fs::read_dir(&target_dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .contains(".omnipilot-subtitle-")),
        "failed write must clean its random temp file"
    );

    env.ctx
        .modules
        .update(
            "subtitle_fetch",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({
                    "target_dir": target_dir.to_string_lossy(),
                    "url": format!("{}/a.srt", mock.base),
                    "filename": "new.srt"
                })),
                interval_secs: None,
            },
        )
        .await
        .expect("configure new target");
    let saved = runtime.run_now("subtitle_fetch").await.expect("run saved");
    assert_eq!(saved.status, "ok", "{}", saved.summary);
    assert_eq!(
        std::fs::read_to_string(target_dir.join("new.srt")).expect("saved subtitle"),
        srt
    );
    assert!(
        std::fs::read_dir(&target_dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .contains(".omnipilot-subtitle-")),
        "successful write must remove its temp file"
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn webhook_retries_share_one_total_deadline() {
    let env = test_env("webhook-deadline", true).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind slow");
    let addr = listener.local_addr().expect("slow addr");
    let slow = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
            });
        }
    });
    let record = manual_webhook(&format!("http://{addr}/slow"), "deadline-secret");
    let started = tokio::time::Instant::now();
    let result = deliver_webhook(
        &env.ctx,
        &record,
        "transfer_completed",
        &json!({"transfer_id": 1}),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(!result.ok);
    assert_eq!(result.attempts, 1, "deadline must stop further retries");
    assert!(
        elapsed < Duration::from_millis(1_800),
        "total delivery must respect the 1s timeout, took {elapsed:?}"
    );
    slow.abort();
}

#[tokio::test]
async fn run_now_is_single_flight_per_module() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind slow site");
    let addr = listener.local_addr().expect("slow addr");
    let slow = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
            });
        }
    });
    let env = test_env("run-now-flight", true).await;
    env.ctx
        .sites
        .create(&new_site(&format!("http://{addr}")))
        .await
        .expect("site");
    env.ctx
        .modules
        .update(
            "site_checkin",
            &BuiltinModulePatch {
                enabled: Some(false),
                config: Some(json!({"path": "/checkin", "method": "GET"})),
                interval_secs: None,
            },
        )
        .await
        .expect("configure site_checkin");
    let runtime = ModuleRuntime::start(env.ctx.clone()).await.expect("start");
    let first = runtime.clone();
    let second = runtime.clone();
    let (left, right) = tokio::join!(
        first.run_now("site_checkin"),
        second.run_now("site_checkin")
    );
    let results = [left, right];
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Ok(outcome) if outcome.status == "ok"))
            .count(),
        1,
        "exactly one immediate run should execute: {results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(PluginError::Busy(_))))
            .count(),
        1,
        "second concurrent run must fail fast with Busy: {results:?}"
    );
    runtime.shutdown().await;
    slow.abort();
}

#[test]
fn config_redaction_handles_uppercase_url_scheme() {
    let config = json!({
        "url": "HTTPS://hooks.slack.com/services/T/B/X?token=uppercase-secret",
        "safe": "visible"
    });
    assert!(config_has_secret(&config));
    let redacted = redact_config(&config);
    let text = serde_json::to_string(&redacted).expect("redacted config");
    assert!(!text.contains("uppercase-secret"), "{text}");
    assert!(!text.contains("/services/T/B/X"), "{text}");
    assert!(
        text.to_ascii_lowercase()
            .contains("https://hooks.slack.com/"),
        "{text}"
    );
    assert_eq!(redacted["safe"], "visible");
}
