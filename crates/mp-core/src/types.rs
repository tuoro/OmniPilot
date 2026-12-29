use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

macro_rules! impl_string_enum_serde {
    ($ty:ty, $label:literal) => {
        impl Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct EnumVisitor;

                impl serde::de::Visitor<'_> for EnumVisitor {
                    type Value = $ty;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(formatter, "a MoviePilot {} string", $label)
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                    where
                        E: serde::de::Error,
                    {
                        <$ty>::ALL
                            .iter()
                            .copied()
                            .find(|item| item.as_str() == value)
                            .ok_or_else(|| {
                                E::custom(format_args!("unknown {} value: {value}", $label))
                            })
                    }
                }

                deserializer.deserialize_str(EnumVisitor)
            }
        }
    };
}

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

impl_string_enum_serde!(MediaType, "MediaType");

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
    /// 序列化时必须保留 `"command.excute"` 原值。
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

impl_string_enum_serde!(EventType, "EventType");

/// 同步链式事件类型，字符串取值与 MoviePilot v3 `ChainEventType` 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChainEventType {
    /// 插件数据重置前。
    PluginDataReset,
    /// 名称识别。
    NameRecognize,
    /// 音乐名称识别。
    MusicNameRecognize,
    /// 媒体识别。
    MediaRecognize,
    /// 音乐媒体识别。
    MusicMediaRecognize,
    /// 音乐身份解析。
    MusicIdentityResolve,
    /// 认证验证。
    AuthVerification,
    /// 认证拦截。
    AuthIntercept,
    /// 通知发送前拦截。
    NotificationIntercept,
    /// 渠道申请、批准或增权前拦截。
    ChannelAuthorizationIntercept,
    /// 命令注册。
    CommandRegister,
    /// 整理重命名。
    TransferRename,
    /// 整理重命名上下文构建。
    TransferRenameBuild,
    /// 整理拦截。
    TransferIntercept,
    /// 整理覆盖检查。
    TransferOverwriteCheck,
    /// 资源选择。
    ResourceSelection,
    /// 资源下载。
    ResourceDownload,
    /// 资源提交下载器前。
    ResourceSubmit,
    /// 探索数据源。
    DiscoverSource,
    /// 媒体识别转换。
    MediaRecognizeConvert,
    /// 推荐数据源。
    RecommendSource,
    /// 工作流执行。
    WorkflowExecution,
    /// 存储操作选择。
    StorageOperSelection,
    /// Agent LLM 供应商选择。
    AgentLlmProvider,
    /// 订阅总集数刷新。
    SubscribeEpisodesRefresh,
    /// 订阅完成检查。
    SubscribeCompletionCheck,
}

impl ChainEventType {
    /// 全部取值，顺序与上游定义一致。
    pub const ALL: [Self; 26] = [
        Self::PluginDataReset,
        Self::NameRecognize,
        Self::MusicNameRecognize,
        Self::MediaRecognize,
        Self::MusicMediaRecognize,
        Self::MusicIdentityResolve,
        Self::AuthVerification,
        Self::AuthIntercept,
        Self::NotificationIntercept,
        Self::ChannelAuthorizationIntercept,
        Self::CommandRegister,
        Self::TransferRename,
        Self::TransferRenameBuild,
        Self::TransferIntercept,
        Self::TransferOverwriteCheck,
        Self::ResourceSelection,
        Self::ResourceDownload,
        Self::ResourceSubmit,
        Self::DiscoverSource,
        Self::MediaRecognizeConvert,
        Self::RecommendSource,
        Self::WorkflowExecution,
        Self::StorageOperSelection,
        Self::AgentLlmProvider,
        Self::SubscribeEpisodesRefresh,
        Self::SubscribeCompletionCheck,
    ];

    /// 返回上游契约中的稳定事件值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PluginDataReset => "plugin.data.reset",
            Self::NameRecognize => "name.recognize",
            Self::MusicNameRecognize => "music.name.recognize",
            Self::MediaRecognize => "media.recognize",
            Self::MusicMediaRecognize => "music.media.recognize",
            Self::MusicIdentityResolve => "music.identity.resolve",
            Self::AuthVerification => "auth.verification",
            Self::AuthIntercept => "auth.intercept",
            Self::NotificationIntercept => "notification.intercept",
            Self::ChannelAuthorizationIntercept => "channel.authorization.intercept",
            Self::CommandRegister => "command.register",
            Self::TransferRename => "transfer.rename",
            Self::TransferRenameBuild => "transfer.rename.build",
            Self::TransferIntercept => "transfer.intercept",
            Self::TransferOverwriteCheck => "transfer.overwrite.check",
            Self::ResourceSelection => "resource.selection",
            Self::ResourceDownload => "resource.download",
            Self::ResourceSubmit => "resource.submit",
            Self::DiscoverSource => "discover.source",
            Self::MediaRecognizeConvert => "media.recognize.convert",
            Self::RecommendSource => "recommend.source",
            Self::WorkflowExecution => "workflow.execution",
            Self::StorageOperSelection => "storage.operation",
            Self::AgentLlmProvider => "agent.llm.provider",
            Self::SubscribeEpisodesRefresh => "subscribe.episodes.refresh",
            Self::SubscribeCompletionCheck => "subscribe.completion.check",
        }
    }
}

impl fmt::Display for ChainEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl_string_enum_serde!(ChainEventType, "ChainEventType");

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{ChainEventType, EventType, MediaType};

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

    #[test]
    fn chain_event_type_values_match_upstream() {
        let expected = [
            "plugin.data.reset",
            "name.recognize",
            "music.name.recognize",
            "media.recognize",
            "music.media.recognize",
            "music.identity.resolve",
            "auth.verification",
            "auth.intercept",
            "notification.intercept",
            "channel.authorization.intercept",
            "command.register",
            "transfer.rename",
            "transfer.rename.build",
            "transfer.intercept",
            "transfer.overwrite.check",
            "resource.selection",
            "resource.download",
            "resource.submit",
            "discover.source",
            "media.recognize.convert",
            "recommend.source",
            "workflow.execution",
            "storage.operation",
            "agent.llm.provider",
            "subscribe.episodes.refresh",
            "subscribe.completion.check",
        ];
        let actual: Vec<&str> = ChainEventType::ALL
            .iter()
            .map(|kind| kind.as_str())
            .collect();
        assert_eq!(actual.len(), 26);
        assert_eq!(actual, expected);
        let unique: HashSet<&str> = actual.iter().copied().collect();
        assert_eq!(unique.len(), expected.len());
        assert_eq!(
            ChainEventType::SubscribeCompletionCheck.to_string(),
            "subscribe.completion.check"
        );
    }

    #[test]
    fn enums_serialize_and_deserialize_with_upstream_strings() {
        let event_json = serde_json::to_string(&EventType::CommandExecute)
            .expect("EventType serializes to a JSON string");
        assert_eq!(event_json, "\"command.excute\"");
        let event: EventType =
            serde_json::from_str("\"command.excute\"").expect("upstream event value deserializes");
        assert_eq!(event, EventType::CommandExecute);

        let config_json = serde_json::to_string(&EventType::ConfigChanged)
            .expect("ConfigChanged serializes to a JSON string");
        assert_eq!(config_json, "\"config.updated\"");
        let config: EventType = serde_json::from_str("\"config.updated\"")
            .expect("config.updated deserializes to ConfigChanged");
        assert_eq!(config, EventType::ConfigChanged);

        let chain_json = serde_json::to_string(&ChainEventType::AuthVerification)
            .expect("ChainEventType serializes to a JSON string");
        assert_eq!(chain_json, "\"auth.verification\"");
        let chain: ChainEventType = serde_json::from_str("\"auth.verification\"")
            .expect("upstream chain event value deserializes");
        assert_eq!(chain, ChainEventType::AuthVerification);

        let media_json =
            serde_json::to_string(&MediaType::Tv).expect("MediaType serializes to a JSON string");
        assert_eq!(media_json, "\"电视剧\"");
        let media: MediaType =
            serde_json::from_str("\"电视剧\"").expect("upstream media value deserializes");
        assert_eq!(media, MediaType::Tv);
    }

    #[test]
    fn unknown_enum_strings_are_rejected() {
        assert!(serde_json::from_str::<EventType>("\"unknown.event\"").is_err());
        assert!(serde_json::from_str::<ChainEventType>("\"unknown.chain\"").is_err());
        assert!(serde_json::from_str::<MediaType>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<EventType>("1").is_err());
    }

    #[test]
    fn all_enum_values_round_trip() {
        for value in EventType::ALL {
            let encoded = serde_json::to_string(&value).expect("EventType encodes");
            let decoded: EventType = serde_json::from_str(&encoded).expect("EventType decodes");
            assert_eq!(decoded, value);
        }
        for value in ChainEventType::ALL {
            let encoded = serde_json::to_string(&value).expect("ChainEventType encodes");
            let decoded: ChainEventType =
                serde_json::from_str(&encoded).expect("ChainEventType decodes");
            assert_eq!(decoded, value);
        }
        for value in MediaType::ALL {
            let encoded = serde_json::to_string(&value).expect("MediaType encodes");
            let decoded: MediaType = serde_json::from_str(&encoded).expect("MediaType decodes");
            assert_eq!(decoded, value);
        }
    }
}
