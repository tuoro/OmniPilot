//! 外部 Webhook 分发：有界队列（128）+ 并发 4 + HMAC-SHA256 + 最多 2 次指数退避重试。

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::url_secrets;
use omni_clients::ClientError;
use omni_core::Event;
use omni_storage::WebhookRecord;
use serde::Serialize;
use serde_json::json;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::context::PluginContext;
use crate::notifications::sign_payload;

/// Webhook 有界队列容量。
pub const WEBHOOK_QUEUE_CAPACITY: usize = 128;
/// Webhook 最大并发分发数。
pub const WEBHOOK_CONCURRENCY: usize = 4;
/// 最多重试次数（不含首次尝试）。
pub const WEBHOOK_MAX_RETRIES: u32 = 2;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(200);

/// 单次 Webhook 投递结果。
#[derive(Debug, Clone, Serialize)]
pub struct WebhookDeliveryResult {
    /// 是否成功（2xx）。
    pub ok: bool,
    /// 实际尝试次数（1..=3）。
    pub attempts: u32,
    /// 最后一次 HTTP 状态码（若可获取）。
    pub status: Option<u16>,
    /// 脱敏后的结果/错误摘要。
    pub message: String,
}

/// 判断 Webhook 是否订阅该事件（空列表 = 全部）。
#[must_use]
pub fn webhook_matches_event(record: &WebhookRecord, event: &str) -> bool {
    record.events.is_empty() || record.events.iter().any(|item| item == event)
}

fn payload_bytes(
    event_name: &str,
    timestamp: u64,
    data: &serde_json::Value,
) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&json!({
        "event": event_name,
        "timestamp": timestamp,
        "data": data,
    }))
    .map_err(|error| format!("failed to encode webhook payload: {error}"))
}

fn timestamp_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 发送一次 Webhook（含最多 2 次重试）；所有错误均已脱敏。
pub async fn deliver_webhook(
    ctx: &PluginContext,
    record: &WebhookRecord,
    event_name: &str,
    data: &serde_json::Value,
) -> WebhookDeliveryResult {
    let started = Instant::now();
    let timestamp = timestamp_now();
    let body = match payload_bytes(event_name, timestamp, data) {
        Ok(body) => body,
        Err(message) => {
            return WebhookDeliveryResult {
                ok: false,
                attempts: 0,
                status: None,
                message,
            };
        }
    };
    let url = match Url::parse(&record.url) {
        Ok(url) => url,
        Err(error) => {
            return WebhookDeliveryResult {
                ok: false,
                attempts: 0,
                status: None,
                message: format!("invalid webhook url: {error}"),
            };
        }
    };
    let mut secrets = url_secrets(&url);
    if let Some(secret) = record.secret.as_deref() {
        secrets.push(secret.to_owned());
    }
    let mut headers: Vec<(String, String)> = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), "OmniPilot/0.1".to_owned()),
        ("X-OmniPilot-Event".to_owned(), event_name.to_owned()),
        ("X-OmniPilot-Timestamp".to_owned(), timestamp.to_string()),
    ];
    if let Some(secret) = record.secret.as_deref() {
        headers.push((
            "X-OmniPilot-Signature".to_owned(),
            sign_payload(secret, &body),
        ));
    }
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let timeout = Duration::from_secs(u64::try_from(record.timeout_secs).unwrap_or(10).max(1));
    // 单次投递（首次 + 所有重试 + 退避）共享同一个端到端 deadline。
    let deadline = Instant::now() + timeout;
    let mut attempts = 0_u32;
    let mut last_status = None;
    let mut last_message = "webhook delivery failed".to_owned();
    for attempt in 0..=WEBHOOK_MAX_RETRIES {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_message = "webhook delivery deadline exceeded".to_owned();
            break;
        }
        attempts = attempts.saturating_add(1);
        match ctx
            .http
            .external_post_with_status(
                "webhook",
                &url,
                &header_refs,
                &body,
                remaining,
                &secret_refs,
                ctx.allow_private_network(),
            )
            .await
        {
            Ok((status, _)) if (200..300).contains(&status) => {
                return WebhookDeliveryResult {
                    ok: true,
                    attempts,
                    status: Some(status),
                    message: format!("delivered in {}ms", started.elapsed().as_millis()),
                };
            }
            Ok((status, _)) => {
                last_status = Some(status);
                last_message = format!("webhook returned HTTP {status}");
            }
            Err(error) => {
                last_status = match &error {
                    ClientError::Status { status, .. } => Some(*status),
                    _ => None,
                };
                let redacted = error.redact_secrets(&secret_refs);
                last_message = redacted.to_string();
            }
        }
        if attempt < WEBHOOK_MAX_RETRIES {
            let delay = RETRY_BASE_DELAY.saturating_mul(1_u32 << attempt);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining <= delay {
                last_message = "webhook delivery deadline exceeded".to_owned();
                break;
            }
            tokio::time::sleep(delay).await;
        }
    }
    WebhookDeliveryResult {
        ok: false,
        attempts,
        status: last_status,
        message: last_message,
    }
}

/// Webhook 分发器。
#[derive(Clone)]
pub struct WebhookDispatcher {
    ctx: PluginContext,
}

impl WebhookDispatcher {
    /// 构造分发器。
    #[must_use]
    pub fn new(ctx: PluginContext) -> Self {
        Self { ctx }
    }

    /// 按事件过滤并向所有启用的 Webhook 分发。
    pub async fn dispatch_event(&self, event: &Event) {
        let event_name = event.event_type.as_str();
        let Ok(webhooks) = self.ctx.webhooks.list_enabled().await else {
            return;
        };
        for record in webhooks {
            if webhook_matches_event(&record, event_name) {
                let _ = deliver_webhook(&self.ctx, &record, event_name, &event.data).await;
            }
        }
    }

    /// 向指定 Webhook 发送测试事件。
    pub async fn send_test(&self, record: &WebhookRecord) -> WebhookDeliveryResult {
        deliver_webhook(
            &self.ctx,
            record,
            "test",
            &json!({"message": "OmniPilot test webhook", "test": true}),
        )
        .await
    }
}

async fn webhook_worker(
    ctx: PluginContext,
    receiver: Arc<Mutex<mpsc::Receiver<Event>>>,
    cancel: CancellationToken,
) {
    loop {
        let next = {
            let mut guard = receiver.lock().await;
            guard.recv().await
        };
        let Some(event) = next else {
            break;
        };
        let dispatcher = WebhookDispatcher::new(ctx.clone());
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = dispatcher.dispatch_event(&event) => {}
        }
    }
}

/// 事件监听 + 有界队列（128）+ 4 个并发 worker。
pub async fn run_webhook_dispatcher(ctx: PluginContext, cancel: CancellationToken) {
    let mut bus = ctx.events.subscribe();
    let (sender, receiver) = mpsc::channel::<Event>(WEBHOOK_QUEUE_CAPACITY);
    let shared_receiver = Arc::new(Mutex::new(receiver));
    let mut workers = JoinSet::new();
    for _ in 0..WEBHOOK_CONCURRENCY {
        let ctx = ctx.clone();
        let receiver = Arc::clone(&shared_receiver);
        let worker_cancel = cancel.clone();
        let guard = ctx.begin_worker_task();
        workers.spawn(async move {
            let _guard = guard;
            webhook_worker(ctx, receiver, worker_cancel).await;
        });
    }
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            event = bus.recv() => {
                match event {
                    Ok(event) => {
                        if sender.try_send(event).is_err() {
                            // 有界队列满时丢弃，不阻塞事件总线。
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "webhook event listener lagged; events dropped");
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    drop(sender);
    while workers.join_next().await.is_some() {}
}
