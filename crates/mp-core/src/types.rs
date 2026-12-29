use std::fmt;

/// 媒体条目的业务类型，字符串取值与 MoviePilot v3 `MediaType` 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaType {
    /// 电影。
    Movie,
    /// 电视剧。
    Tv,
    /// 音乐。
    Music,
    /// 系列（合集）。
    Collection,
    /// 未知。
    Unknown,
}

impl MediaType {
    /// 全部取值，顺序与上游定义一致。
    pub const ALL: [Self; 5] = [
        Self::Movie,
        Self::Tv,
        Self::Music,
        Self::Collection,
        Self::Unknown,
    ];

    /// 返回上游契约中的稳定字符串值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "电影",
            Self::Tv => "电视剧",
            Self::Music => "音乐",
            Self::Collection => "系列",
            Self::Unknown => "未知",
        }
    }
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 异步广播事件类型，字符串取值与 MoviePilot v3 `EventType` 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventType {
    /// 插件需要重载。
    PluginReload,
    /// 触发插件动作。
    PluginAction,
    /// 插件触发事件。
    PluginTriggered,
    /// 执行命令。
    ///
    /// 上游成员名为 `CommandExcute`，事件值为 `"command.excute"`；为兼容上游拼写，
    /// 未来引入 serde 序列化时必须保留 `"command.excute"` 原值。
    CommandExecute,
    /// 站点已删除。
    SiteDeleted,
    /// 站点已更新。
    SiteUpdated,
    /// 站点已刷新。
    SiteRefreshed,
    /// 媒体文件整理完成。
    TransferComplete,
    /// 媒体文件整理失败。
    TransferFailed,
    /// 字幕整理完成。
    SubtitleTransferComplete,
    /// 字幕整理失败。
    SubtitleTransferFailed,
    /// 音频文件整理完成。
    AudioTransferComplete,
    /// 音频文件整理失败。
    AudioTransferFailed,
    /// 下载已添加。
    DownloadAdded,
    /// 删除历史记录。
    HistoryDeleted,
    /// 删除下载源文件。
    DownloadFileDeleted,
    /// 删除下载任务。
    DownloadDeleted,
    /// 收到用户外来消息。
    UserMessage,
    /// 收到 Webhook 消息。
    WebhookMessage,
    /// 发送消息通知。
    NoticeMessage,
    /// 通知预处理、接管、取消或排队。
    NotificationPrepared,
    /// 通知投递尝试完成。
    NotificationSent,
    /// 渠道授权申请已登记或复用。
    ChannelAuthorizationRequested,
    /// 渠道授权状态或权限已变更。
    ChannelAuthorizationChanged,
    /// 订阅已添加。
    SubscribeAdded,
    /// 订阅已调整。
    SubscribeModified,
    /// 订阅已删除。
    SubscribeDeleted,
    /// 订阅已完成。
    SubscribeComplete,
    /// 系统错误。
    SystemError,
    /// 刮削元数据。
    MetadataScrape,
    /// 模块需要重载。
    ModuleReload,
    /// 配置项更新。
    ConfigChanged,
    /// 消息交互动作。
    MessageAction,
    /// 执行工作流。
    WorkflowExecute,
    /// Agent Tokens 用量。
    AgentTokensUsage,
}

impl EventType {
    /// 全部取值，顺序与上游定义一致。
    pub const ALL: [Self; 35] = [
        Self::PluginReload,
        Self::PluginAction,
        Self::PluginTriggered,
        Self::CommandExecute,
        Self::SiteDeleted,
        Self::SiteUpdated,
        Self::SiteRefreshed,
        Self::TransferComplete,
        Self::TransferFailed,
        Self::SubtitleTransferComplete,
        Self::SubtitleTransferFailed,
        Self::AudioTransferComplete,
        Self::AudioTransferFailed,
        Self::DownloadAdded,
        Self::HistoryDeleted,
        Self::DownloadFileDeleted,
        Self::DownloadDeleted,
        Self::UserMessage,
        Self::WebhookMessage,
        Self::NoticeMessage,
        Self::NotificationPrepared,
        Self::NotificationSent,
        Self::ChannelAuthorizationRequested,
        Self::ChannelAuthorizationChanged,
        Self::SubscribeAdded,
        Self::SubscribeModified,
        Self::SubscribeDeleted,
        Self::SubscribeComplete,
        Self::SystemError,
        Self::MetadataScrape,
        Self::ModuleReload,
        Self::ConfigChanged,
        Self::MessageAction,
        Self::WorkflowExecute,
        Self::AgentTokensUsage,
    ];

    /// 返回上游契约中的稳定事件值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PluginReload => "plugin.reload",
            Self::PluginAction => "plugin.action",
            Self::PluginTriggered => "plugin.triggered",
            Self::CommandExecute => "command.excute",
            Self::SiteDeleted => "site.deleted",
            Self::SiteUpdated => "site.updated",
            Self::SiteRefreshed => "site.refreshed",
            Self::TransferComplete => "transfer.complete",
            Self::TransferFailed => "transfer.failed",
            Self::SubtitleTransferComplete => "transfer.subtitle.complete",
            Self::SubtitleTransferFailed => "transfer.subtitle.failed",
            Self::AudioTransferComplete => "transfer.audio.complete",
            Self::AudioTransferFailed => "transfer.audio.failed",
            Self::DownloadAdded => "download.added",
            Self::HistoryDeleted => "history.deleted",
            Self::DownloadFileDeleted => "downloadfile.deleted",
            Self::DownloadDeleted => "download.deleted",
            Self::UserMessage => "user.message",
            Self::WebhookMessage => "webhook.message",
            Self::NoticeMessage => "notice.message",
            Self::NotificationPrepared => "notification.prepared",
            Self::NotificationSent => "notification.sent",
            Self::ChannelAuthorizationRequested => "channel.authorization.requested",
            Self::ChannelAuthorizationChanged => "channel.authorization.changed",
            Self::SubscribeAdded => "subscribe.added",
            Self::SubscribeModified => "subscribe.modified",
            Self::SubscribeDeleted => "subscribe.deleted",
            Self::SubscribeComplete => "subscribe.complete",
            Self::SystemError => "system.error",
            Self::MetadataScrape => "metadata.scrape",
            Self::ModuleReload => "module.reload",
            Self::ConfigChanged => "config.updated",
            Self::MessageAction => "message.action",
            Self::WorkflowExecute => "workflow.execute",
            Self::AgentTokensUsage => "agent.tokens.usage",
        }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{EventType, MediaType};

    #[test]
    fn media_type_values_match_upstream() {
        let values: Vec<&str> = MediaType::ALL.iter().map(|kind| kind.as_str()).collect();
        assert_eq!(values, ["电影", "电视剧", "音乐", "系列", "未知"]);
        assert_eq!(MediaType::Movie.to_string(), "电影");
    }

    #[test]
    fn event_type_values_match_upstream() {
        let expected = [
            "plugin.reload",
            "plugin.action",
            "plugin.triggered",
            "command.excute",
            "site.deleted",
            "site.updated",
            "site.refreshed",
            "transfer.complete",
            "transfer.failed",
            "transfer.subtitle.complete",
            "transfer.subtitle.failed",
            "transfer.audio.complete",
            "transfer.audio.failed",
            "download.added",
            "history.deleted",
            "downloadfile.deleted",
            "download.deleted",
            "user.message",
            "webhook.message",
            "notice.message",
            "notification.prepared",
            "notification.sent",
            "channel.authorization.requested",
            "channel.authorization.changed",
            "subscribe.added",
            "subscribe.modified",
            "subscribe.deleted",
            "subscribe.complete",
            "system.error",
            "metadata.scrape",
            "module.reload",
            "config.updated",
            "message.action",
            "workflow.execute",
            "agent.tokens.usage",
        ];
        let actual: Vec<&str> = EventType::ALL.iter().map(|kind| kind.as_str()).collect();
        assert_eq!(actual, expected);
        let unique: HashSet<&str> = actual.iter().copied().collect();
        assert_eq!(unique.len(), expected.len());
        assert_eq!(
            EventType::AgentTokensUsage.to_string(),
            "agent.tokens.usage"
        );
    }
}
