use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// OmniPilot 原生领域事件；只包含当前真实发射的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OmniEvent {
    /// 系统设置已写入或删除。
    SettingsUpdated,
    /// 站点已创建、更新、设置 Cookie 或同步 CookieCloud。
    SiteUpdated,
    /// 站点已删除。
    SiteDeleted,
    /// 一次搜索已完成（非流式或流式终态）。
    SearchCompleted,
    /// 下载任务已提交到下载器并写入持久化任务表。
    DownloadAdded,
    /// 下载任务状态或参数已更新（暂停/恢复/限速/标签/路径）。
    DownloadUpdated,
    /// 下载任务已删除（标记 deleted）。
    DownloadDeleted,
}

impl OmniEvent {
    /// 返回线上稳定字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SettingsUpdated => "settings_updated",
            Self::SiteUpdated => "site_updated",
            Self::SiteDeleted => "site_deleted",
            Self::SearchCompleted => "search_completed",
            Self::DownloadAdded => "download_added",
            Self::DownloadUpdated => "download_updated",
            Self::DownloadDeleted => "download_deleted",
        }
    }
}

/// 事件总线中流转的最小事件对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// 事件类型。
    pub event_type: OmniEvent,
    /// 事件载荷；绝不包含凭据明文。
    pub data: Value,
}

impl Event {
    /// 使用指定事件类型与载荷构造事件。
    #[must_use]
    pub fn new(event_type: OmniEvent, data: Value) -> Self {
        Self { event_type, data }
    }

    /// 构造设置更新事件（仅携带键，不携带值）。
    #[must_use]
    pub fn settings_updated(key: impl Into<String>) -> Self {
        Self::new(OmniEvent::SettingsUpdated, json!({"key": key.into()}))
    }

    /// 构造站点更新事件。
    #[must_use]
    pub fn site_updated(site_id: i64, domain: impl Into<String>) -> Self {
        Self::new(
            OmniEvent::SiteUpdated,
            json!({"site_id": site_id, "domain": domain.into()}),
        )
    }

    /// 构造站点删除事件。
    #[must_use]
    pub fn site_deleted(site_id: i64, domain: impl Into<String>) -> Self {
        Self::new(
            OmniEvent::SiteDeleted,
            json!({"site_id": site_id, "domain": domain.into()}),
        )
    }

    /// 构造搜索完成事件。
    #[must_use]
    pub fn search_completed(scope: impl Into<String>, result_count: usize) -> Self {
        Self::new(
            OmniEvent::SearchCompleted,
            json!({"scope": scope.into(), "result_count": result_count}),
        )
    }

    /// 构造下载添加事件（绝不携带凭据）。
    #[must_use]
    pub fn download_added(
        downloader_id: i64,
        info_hash: impl Into<String>,
        user_id: i64,
        title: impl Into<String>,
        duplicate: bool,
    ) -> Self {
        Self::new(
            OmniEvent::DownloadAdded,
            json!({
                "downloader_id": downloader_id,
                "info_hash": info_hash.into(),
                "user_id": user_id,
                "title": title.into(),
                "duplicate": duplicate,
            }),
        )
    }

    /// 构造下载更新事件。
    #[must_use]
    pub fn download_updated(
        downloader_id: i64,
        info_hash: impl Into<String>,
        user_id: i64,
        action: impl Into<String>,
    ) -> Self {
        Self::new(
            OmniEvent::DownloadUpdated,
            json!({
                "downloader_id": downloader_id,
                "info_hash": info_hash.into(),
                "user_id": user_id,
                "action": action.into(),
            }),
        )
    }

    /// 构造下载删除事件。
    #[must_use]
    pub fn download_deleted(
        downloader_id: i64,
        info_hash: impl Into<String>,
        user_id: i64,
        delete_files: bool,
    ) -> Self {
        Self::new(
            OmniEvent::DownloadDeleted,
            json!({
                "downloader_id": downloader_id,
                "info_hash": info_hash.into(),
                "user_id": user_id,
                "delete_files": delete_files,
            }),
        )
    }
}

/// 基于 `tokio::sync::broadcast` 的轻量有界异步事件总线。
#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<Event>,
}

impl EventBus {
    /// 默认事件缓冲区容量。
    pub const DEFAULT_CAPACITY: usize = 256;

    /// 创建指定容量的有界事件总线；容量为 `0` 时按 `1` 处理。
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let (sender, _receiver) = broadcast::channel(capacity);
        Self { sender }
    }

    /// 发布事件，返回当前接收者数量；无订阅者时返回 `0` 且不报错。
    pub fn publish(&self, event: Event) -> usize {
        self.sender.send(event).unwrap_or(0)
    }

    /// 创建一个新的订阅接收端。
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.sender.subscribe()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::broadcast::error::TryRecvError;

    use super::{Event, EventBus, OmniEvent};

    #[test]
    fn publish_without_subscribers_is_not_an_error() {
        let bus = EventBus::default();
        assert_eq!(bus.publish(Event::settings_updated("tmdb.api_key")), 0);
    }

    #[tokio::test]
    async fn subscribers_receive_published_events() {
        let bus = EventBus::default();
        let mut receiver = bus.subscribe();
        let delivered = bus.publish(Event::settings_updated("tmdb.api_key"));
        assert_eq!(delivered, 1);
        let event = receiver.recv().await.expect("event is delivered");
        assert_eq!(event.event_type, OmniEvent::SettingsUpdated);
        assert_eq!(event.data, json!({"key": "tmdb.api_key"}));
    }

    #[tokio::test]
    async fn slow_subscriber_lags_instead_of_growing_unbounded() {
        let bus = EventBus::new(2);
        let mut receiver = bus.subscribe();
        assert_eq!(bus.publish(Event::site_updated(1, "a.example")), 1);
        assert_eq!(bus.publish(Event::site_updated(2, "b.example")), 1);
        assert_eq!(bus.publish(Event::site_deleted(3, "c.example")), 1);

        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Lagged(1))));
        let second = receiver.try_recv().expect("second event is retained");
        let third = receiver.try_recv().expect("third event is retained");
        assert_eq!(second.event_type, OmniEvent::SiteUpdated);
        assert_eq!(third.event_type, OmniEvent::SiteDeleted);
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn event_strings_are_snake_case_and_round_trip() {
        for (value, expected) in [
            (OmniEvent::SettingsUpdated, "settings_updated"),
            (OmniEvent::SiteUpdated, "site_updated"),
            (OmniEvent::SiteDeleted, "site_deleted"),
            (OmniEvent::SearchCompleted, "search_completed"),
        ] {
            assert_eq!(value.as_str(), expected);
            let encoded = serde_json::to_string(&value).expect("event encodes");
            assert_eq!(encoded, format!("\"{expected}\""));
            let decoded: OmniEvent = serde_json::from_str(&encoded).expect("event decodes");
            assert_eq!(decoded, value);
        }
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let bus = EventBus::new(0);
        let mut receiver = bus.subscribe();
        assert_eq!(bus.publish(Event::search_completed("title", 3)), 1);
        let event = receiver
            .try_recv()
            .expect("clamped capacity keeps one event");
        assert_eq!(event.event_type, OmniEvent::SearchCompleted);
    }
}
