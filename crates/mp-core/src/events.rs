use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::types::EventType;

/// 事件总线中流转的最小事件对象。
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// 事件类型，字符串语义与上游 `EventType` 一致。
    pub event_type: EventType,
    /// 事件载荷，使用 JSON 值避免为每个事件引入额外模型。
    pub data: Value,
}

impl Event {
    /// 使用指定事件类型与载荷构造事件。
    #[must_use]
    pub fn new(event_type: EventType, data: Value) -> Self {
        Self { event_type, data }
    }

    /// 构造不带载荷的事件。
    #[must_use]
    pub fn empty(event_type: EventType) -> Self {
        Self {
            event_type,
            data: Value::Null,
        }
    }

    /// 构造配置变更事件，载荷包含配置键与写入后的值。
    #[must_use]
    pub fn config_changed(key: impl Into<String>, value: Value) -> Self {
        Self::new(
            EventType::ConfigChanged,
            json!({"key": key.into(), "value": value}),
        )
    }
}

/// 基于 `tokio::sync::broadcast` 的轻量有界异步事件总线。
///
/// 环形缓冲区容量固定，慢订阅者只会收到 `Lagged` 而不会导致内存无界增长。
/// 没有订阅者时 [`Self::publish`] 静默丢弃事件并返回 `0`，不视为错误。
#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<Event>,
}

impl EventBus {
    /// 默认事件缓冲区容量。
    pub const DEFAULT_CAPACITY: usize = 256;

    /// 创建指定容量的有界事件总线；容量为 `0` 时按 `1` 处理以避免 panic。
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

    use super::{Event, EventBus};
    use crate::types::EventType;

    #[test]
    fn publish_without_subscribers_is_not_an_error() {
        let bus = EventBus::default();
        let delivered = bus.publish(Event::empty(EventType::ModuleReload));
        assert_eq!(delivered, 0);
    }

    #[tokio::test]
    async fn subscribers_receive_published_events() {
        let bus = EventBus::default();
        let mut receiver = bus.subscribe();
        let delivered = bus.publish(Event::config_changed("SITE_NAME", json!("OmniPilot")));
        assert_eq!(delivered, 1);

        let event = receiver.recv().await.expect("event is delivered");
        assert_eq!(event.event_type, EventType::ConfigChanged);
        assert_eq!(
            event.data,
            json!({"key": "SITE_NAME", "value": "OmniPilot"})
        );
    }

    #[tokio::test]
    async fn slow_subscriber_lags_instead_of_growing_unbounded() {
        let bus = EventBus::new(2);
        let mut receiver = bus.subscribe();
        assert_eq!(bus.publish(Event::empty(EventType::SiteUpdated)), 1);
        assert_eq!(bus.publish(Event::empty(EventType::SiteRefreshed)), 1);
        assert_eq!(bus.publish(Event::empty(EventType::SiteDeleted)), 1);

        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Lagged(1))));
        let second = receiver.try_recv().expect("second event is retained");
        let third = receiver.try_recv().expect("third event is retained");
        assert_eq!(second.event_type, EventType::SiteRefreshed);
        assert_eq!(third.event_type, EventType::SiteDeleted);
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let bus = EventBus::new(0);
        let mut receiver = bus.subscribe();
        assert_eq!(bus.publish(Event::empty(EventType::PluginReload)), 1);
        let event = receiver
            .try_recv()
            .expect("clamped capacity keeps one event");
        assert_eq!(event.event_type, EventType::PluginReload);
    }
}
