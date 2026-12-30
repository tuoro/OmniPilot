//! OmniPilot 纯 Rust 插件层：五个内置可开关模块、四种通知渠道与外部 Webhook。
//!
//! 所有网络出口都复用 `omni_clients::HttpClient` 的 DNS-pinned + `.no_proxy()` +
//! `Policy::none()` 安全外部请求；未启用模块/无启用 Webhook 时运行时不会 spawn 任何
//! 后台任务。`ModuleRuntime` 使用 `Arc<Inner>`，取消逻辑仅在 `Inner::drop`，并由
//! `omni-server` 优雅停机链路显式调用有界 `shutdown()`。

mod config;
mod context;
mod error;
mod modules;
mod notifications;
mod runtime;
mod webhook;

pub use config::{config_has_secret, redact_config, redact_url, truncate_utf8, url_secrets};
pub use context::PluginContext;
pub use error::PluginError;
pub use modules::{
    ModuleRunOutcome, SUBTITLE_EXTENSIONS, event_is_transfer_completed, run_media_refresh_listener,
    run_module_once, validate_subtitle_filename,
};
pub use notifications::{
    NOTIFICATION_CONCURRENCY, NOTIFICATION_QUEUE_CAPACITY, NotificationDispatcher,
    NotificationMessage, channel_matches_event, dispatch_to_channel, events_match,
    run_notifications_listener, sign_payload, validate_channel_config,
};
pub use omni_core::is_sensitive_key;
pub use runtime::{ModuleRuntime, RUNTIME_ABORT_DRAIN_TIMEOUT, RUNTIME_SHUTDOWN_TIMEOUT};
pub use webhook::{
    WEBHOOK_CONCURRENCY, WEBHOOK_MAX_RETRIES, WEBHOOK_QUEUE_CAPACITY, WebhookDeliveryResult,
    WebhookDispatcher, deliver_webhook, run_webhook_dispatcher, webhook_matches_event,
};
