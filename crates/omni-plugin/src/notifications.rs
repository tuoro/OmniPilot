//! 四种通知渠道（Telegram / 企业微信 / Bark / 自定义 Webhook）的有界分发。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, Mac};
use omni_core::{Event, OmniEvent};
use omni_storage::{NotificationChannelRecord, NotificationKind};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::config::{redact_url, truncate_utf8, url_secrets};
use crate::context::PluginContext;

/// 通知有界队列容量。
pub const NOTIFICATION_QUEUE_CAPACITY: usize = 128;
/// 通知最大并发分发数。
pub const NOTIFICATION_CONCURRENCY: usize = 4;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 2_000;
const MAX_HEADERS: usize = 16;
const MAX_HEADER_BYTES: usize = 1_024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramConfig {
    bot_token: String,
    chat_id: String,
    #[serde(default)]
    base_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WecomConfig {
    #[serde(default)]
    webhook_url: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BarkConfig {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    device_key: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebhookConfig {
    url: String,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

/// 通知消息（不含凭据）。
#[derive(Debug, Clone)]
pub struct NotificationMessage {
    /// 事件名（测试为 `test`）。
    pub event: String,
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: String,
}

impl NotificationMessage {
    /// 从领域事件构造安全摘要。
    #[must_use]
    pub fn from_event(event: &Event) -> Self {
        let event_name = event.event_type.as_str().to_owned();
        let data = serde_json::to_string(&event.data).unwrap_or_else(|_| "{}".to_owned());
        let body = truncate_utf8(&data, MAX_BODY_BYTES);
        Self {
            title: format!("OmniPilot · {event_name}"),
            body,
            event: event_name,
        }
    }

    /// 测试通知。
    #[must_use]
    pub fn test() -> Self {
        Self {
            event: "test".to_owned(),
            title: "OmniPilot 测试通知".to_owned(),
            body: "这是一条来自 OmniPilot 的测试通知。".to_owned(),
        }
    }
}

fn parse_config<T: for<'de> Deserialize<'de>>(config: &Value) -> Result<T, String> {
    if !config.is_object() {
        return Err("channel config must be a JSON object".to_owned());
    }
    serde_json::from_value(config.clone()).map_err(|error| {
        // 绝不回显 serde 的原始值/JSON 片段（可能含凭据）。
        if error.to_string().starts_with("unknown field") {
            "invalid channel config: unknown field".to_owned()
        } else {
            "invalid channel config: schema mismatch".to_owned()
        }
    })
}

fn validate_url_text(label: &str, raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{label} must not contain control characters"));
    }
    omni_clients::validate_external_url_text(raw).map_err(|error| error.to_string())?;
    Ok(raw.trim().to_owned())
}

/// 校验通知渠道配置结构（API 创建/更新前调用，不发起网络请求）。
pub fn validate_channel_config(kind: NotificationKind, config: &Value) -> Result<(), String> {
    match kind {
        NotificationKind::Telegram => {
            let parsed: TelegramConfig = parse_config(config)?;
            if parsed.bot_token.trim().is_empty() || parsed.chat_id.trim().is_empty() {
                return Err("telegram requires bot_token and chat_id".to_owned());
            }
            if parsed.bot_token.chars().any(char::is_control)
                || parsed.chat_id.chars().any(char::is_control)
            {
                return Err("telegram config must not contain control characters".to_owned());
            }
            if let Some(base) = parsed.base_url.as_deref() {
                validate_url_text("base_url", base)?;
            }
        }
        NotificationKind::Wecom => {
            let parsed: WecomConfig = parse_config(config)?;
            if parsed
                .webhook_url
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
                && parsed
                    .key
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            {
                return Err("wecom requires webhook_url or key".to_owned());
            }
            if let Some(url) = parsed.webhook_url.as_deref() {
                validate_url_text("webhook_url", url)?;
            }
            if let Some(base) = parsed.base_url.as_deref() {
                validate_url_text("base_url", base)?;
            }
            if parsed
                .key
                .as_deref()
                .is_some_and(|key| key.chars().any(char::is_control))
            {
                return Err("wecom key must not contain control characters".to_owned());
            }
        }
        NotificationKind::Bark => {
            let parsed: BarkConfig = parse_config(config)?;
            if parsed
                .url
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
                && parsed
                    .device_key
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            {
                return Err("bark requires url or device_key".to_owned());
            }
            if let Some(url) = parsed.url.as_deref() {
                validate_url_text("url", url)?;
            }
            if let Some(base) = parsed.base_url.as_deref() {
                validate_url_text("base_url", base)?;
            }
            if parsed
                .device_key
                .as_deref()
                .is_some_and(|key| key.chars().any(char::is_control))
            {
                return Err("bark device_key must not contain control characters".to_owned());
            }
        }
        NotificationKind::Webhook => {
            let parsed: WebhookConfig = parse_config(config)?;
            validate_url_text("url", &parsed.url)?;
            if parsed.headers.len() > MAX_HEADERS {
                return Err(format!(
                    "webhook headers cannot exceed {MAX_HEADERS} entries"
                ));
            }
            for (name, value) in &parsed.headers {
                if name.is_empty()
                    || name.len() > 64
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                    || name.eq_ignore_ascii_case("host")
                    || name.eq_ignore_ascii_case("content-length")
                {
                    return Err("webhook header name is invalid".to_owned());
                }
                if value.len() > MAX_HEADER_BYTES || value.chars().any(char::is_control) {
                    return Err("webhook header value is invalid".to_owned());
                }
            }
        }
    }
    Ok(())
}

/// 计算 `sha256=<hex>` 签名头。
#[must_use]
pub fn sign_payload(secret: &str, payload: &[u8]) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return "sha256=invalid".to_owned();
    };
    mac.update(payload);
    let bytes = mac.finalize().into_bytes();
    let mut output = String::with_capacity(7 + bytes.len() * 2);
    output.push_str("sha256=");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn collect_url_query_secrets(url: &Url, secrets: &mut Vec<String>) {
    for (_, value) in url.query_pairs() {
        if !value.is_empty() {
            secrets.push(value.into_owned());
        }
    }
}

async fn send_request(
    ctx: &PluginContext,
    label: &str,
    url: &Url,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    secrets: &[String],
) -> Result<(), String> {
    let header_refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let mut all_secrets: Vec<String> = secrets.to_vec();
    all_secrets.extend(url_secrets(url));
    let secret_refs: Vec<&str> = all_secrets.iter().map(String::as_str).collect();
    ctx.http
        .external_post(
            label,
            url,
            &header_refs,
            &body,
            HTTP_TIMEOUT,
            &secret_refs,
            ctx.allow_private_network(),
        )
        .await
        .map_err(|error| error.redact_secrets(&secret_refs).to_string())?;
    Ok(())
}

/// 向单个渠道分发一条通知；错误信息已脱敏。
pub async fn dispatch_to_channel(
    ctx: &PluginContext,
    channel: &NotificationChannelRecord,
    message: &NotificationMessage,
) -> Result<(), String> {
    match channel.kind {
        NotificationKind::Telegram => {
            let config: TelegramConfig = parse_config(&channel.config)?;
            let base = config
                .base_url
                .as_deref()
                .unwrap_or("https://api.telegram.org");
            let url = Url::parse(&format!(
                "{}/bot{}/sendMessage",
                base.trim_end_matches('/'),
                config.bot_token
            ))
            .map_err(|error| format!("invalid telegram url: {error}"))?;
            let payload = json!({
                "chat_id": config.chat_id,
                "text": format!("{}\n{}", message.title, message.body),
                "disable_web_page_preview": true
            });
            let body = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
            let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
            let mut secrets = vec![config.bot_token.clone(), redact_url(url.as_str())];
            collect_url_query_secrets(&url, &mut secrets);
            send_request(ctx, "telegram", &url, headers, body, &secrets).await
        }
        NotificationKind::Wecom => {
            let config: WecomConfig = parse_config(&channel.config)?;
            let url = if let Some(webhook_url) = config
                .webhook_url
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                Url::parse(webhook_url).map_err(|error| format!("invalid wecom url: {error}"))?
            } else {
                let key = config
                    .key
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| "wecom requires webhook_url or key".to_owned())?;
                let base = config
                    .base_url
                    .as_deref()
                    .unwrap_or("https://qyapi.weixin.qq.com");
                let mut url = Url::parse(&format!(
                    "{}/cgi-bin/webhook/send",
                    base.trim_end_matches('/')
                ))
                .map_err(|error| format!("invalid wecom url: {error}"))?;
                url.query_pairs_mut().append_pair("key", key);
                url
            };
            let payload = json!({
                "msgtype": "text",
                "text": {"content": format!("{}\n{}", message.title, message.body)}
            });
            let body = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
            let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
            let mut secrets = vec![redact_url(url.as_str())];
            if let Some(key) = config.key.as_deref() {
                secrets.push(key.to_owned());
            }
            collect_url_query_secrets(&url, &mut secrets);
            send_request(ctx, "wecom", &url, headers, body, &secrets).await
        }
        NotificationKind::Bark => {
            let config: BarkConfig = parse_config(&channel.config)?;
            let url = if let Some(raw) = config
                .url
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                Url::parse(raw).map_err(|error| format!("invalid bark url: {error}"))?
            } else {
                let device_key = config
                    .device_key
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| "bark requires url or device_key".to_owned())?;
                let base = config.base_url.as_deref().unwrap_or("https://api.day.app");
                Url::parse(&format!("{}/{}", base.trim_end_matches('/'), device_key))
                    .map_err(|error| format!("invalid bark url: {error}"))?
            };
            let payload = json!({"title": message.title, "body": message.body});
            let body = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
            let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
            let mut secrets = vec![redact_url(url.as_str())];
            if let Some(key) = config.device_key.as_deref() {
                secrets.push(key.to_owned());
            }
            collect_url_query_secrets(&url, &mut secrets);
            send_request(ctx, "bark", &url, headers, body, &secrets).await
        }
        NotificationKind::Webhook => {
            let config: WebhookConfig = parse_config(&channel.config)?;
            let url = Url::parse(&config.url)
                .map_err(|error| format!("invalid notification webhook url: {error}"))?;
            let payload = json!({
                "event": message.event,
                "title": message.title,
                "body": message.body,
            });
            let body = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let mut headers = vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("X-OmniPilot-Event".to_owned(), message.event.clone()),
                ("X-OmniPilot-Timestamp".to_owned(), timestamp.to_string()),
            ];
            let mut secrets = vec![redact_url(url.as_str())];
            collect_url_query_secrets(&url, &mut secrets);
            for (name, value) in &config.headers {
                headers.push((name.clone(), value.clone()));
                secrets.push(value.clone());
            }
            if let Some(secret) = config.secret.as_deref().filter(|value| !value.is_empty()) {
                headers.push((
                    "X-OmniPilot-Signature".to_owned(),
                    sign_payload(secret, &body),
                ));
                secrets.push(secret.to_owned());
            }
            send_request(ctx, "notification_webhook", &url, headers, body, &secrets).await
        }
    }
}

/// 判断渠道是否订阅该事件（空列表 = 全部）。
#[must_use]
pub fn channel_matches_event(channel: &NotificationChannelRecord, event: &str) -> bool {
    channel.events.is_empty() || channel.events.iter().any(|item| item == event)
}

/// 通知分发器。
#[derive(Clone)]
pub struct NotificationDispatcher {
    ctx: PluginContext,
}

impl NotificationDispatcher {
    /// 构造分发器。
    #[must_use]
    pub fn new(ctx: PluginContext) -> Self {
        Self { ctx }
    }

    /// 向所有匹配的启用渠道分发领域事件。
    pub async fn dispatch_event(&self, event: &Event) {
        let event_name = event.event_type.as_str();
        let message = NotificationMessage::from_event(event);
        let Ok(channels) = self.ctx.notifications.list_enabled().await else {
            return;
        };
        for channel in channels {
            if channel_matches_event(&channel, event_name) {
                let _ = dispatch_to_channel(&self.ctx, &channel, &message).await;
            }
        }
    }

    /// 向单个渠道发送测试通知。
    pub async fn send_test(&self, channel: &NotificationChannelRecord) -> Result<(), String> {
        dispatch_to_channel(&self.ctx, channel, &NotificationMessage::test()).await
    }

    /// 手动触发模块：向全部启用渠道发送测试通知，返回成功/失败计数。
    pub async fn run_test_all(&self) -> (usize, usize) {
        let mut ok = 0_usize;
        let mut failed = 0_usize;
        let Ok(channels) = self.ctx.notifications.list_enabled().await else {
            return (0, 1);
        };
        let message = NotificationMessage::test();
        for channel in channels {
            match dispatch_to_channel(&self.ctx, &channel, &message).await {
                Ok(()) => ok += 1,
                Err(_) => failed += 1,
            }
        }
        (ok, failed)
    }
}

/// 事件监听 + 有界队列（128）+ 4 个并发 worker。
pub async fn run_notifications_listener(ctx: PluginContext, cancel: CancellationToken) {
    let mut bus = ctx.events.subscribe();
    let (sender, receiver) = mpsc::channel::<Event>(NOTIFICATION_QUEUE_CAPACITY);
    let shared_receiver = Arc::new(tokio::sync::Mutex::new(receiver));
    let mut workers = JoinSet::new();
    for _ in 0..NOTIFICATION_CONCURRENCY {
        let ctx = ctx.clone();
        let receiver = Arc::clone(&shared_receiver);
        let worker_cancel = cancel.clone();
        let guard = ctx.begin_worker_task();
        workers.spawn(async move {
            let _guard = guard;
            loop {
                let next = {
                    let mut guard = receiver.lock().await;
                    guard.recv().await
                };
                let Some(event) = next else {
                    break;
                };
                let dispatcher = NotificationDispatcher::new(ctx.clone());
                tokio::select! {
                    _ = worker_cancel.cancelled() => break,
                    _ = dispatcher.dispatch_event(&event) => {}
                }
            }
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
                            // 队列满或已关闭时丢弃并继续消费事件，绝不无界积压。
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "notification event listener lagged; events dropped");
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

/// 保留给未来独立调用方的事件过滤辅助。
#[must_use]
pub fn events_match(events: &[String], event: OmniEvent) -> bool {
    events.is_empty() || events.iter().any(|item| item == event.as_str())
}

#[cfg(test)]
mod tests {
    use super::{NotificationMessage, sign_payload};
    use omni_core::{Event, OmniEvent};
    use serde_json::json;

    #[test]
    fn signature_is_stable_sha256_hex() {
        let signature = sign_payload("secret", b"{\"hello\":\"world\"}");
        assert!(signature.starts_with("sha256="));
        assert_eq!(signature.len(), 7 + 64);
        assert_eq!(signature, sign_payload("secret", b"{\"hello\":\"world\"}"));
        assert_ne!(signature, sign_payload("other", b"{\"hello\":\"world\"}"));
    }

    #[test]
    fn notification_message_is_bounded() {
        let event = Event::new(
            OmniEvent::TransferCompleted,
            json!({"title": "x".repeat(10_000)}),
        );
        let message = NotificationMessage::from_event(&event);
        assert_eq!(message.event, "transfer_completed");
        assert!(message.body.len() <= 2_000);
    }
}
