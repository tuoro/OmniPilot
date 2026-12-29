//! 插件运行时共享依赖上下文。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use omni_clients::HttpClient;
use omni_core::EventBus;
use omni_storage::{
    BuiltinModuleRepo, MediaServerRepo, NotificationChannelRepo, SiteRepo, SiteStatisticRepo,
    WebhookRepo,
};

/// 模块运行时、通知与 Webhook 共享的依赖集合。
#[derive(Clone)]
pub struct PluginContext {
    /// 共享 HTTP 客户端。
    pub http: HttpClient,
    /// 领域事件总线。
    pub events: EventBus,
    /// 内置模块仓储。
    pub modules: BuiltinModuleRepo,
    /// 通知渠道仓储。
    pub notifications: NotificationChannelRepo,
    /// Webhook 仓储。
    pub webhooks: WebhookRepo,
    /// 站点仓储。
    pub sites: SiteRepo,
    /// 站点统计仓储。
    pub site_stats: SiteStatisticRepo,
    /// 媒体服务器仓储。
    pub media_servers: MediaServerRepo,
    /// 仅测试夹具可置 `true` 以允许本地环回；生产必须为 `false`。
    pub allow_private_network: Arc<AtomicBool>,
    /// 当前存活的监听器 worker 任务数（由运行时统一统计）。
    pub(crate) worker_tasks: Arc<AtomicUsize>,
}

impl PluginContext {
    /// 构造生产上下文（严格拒绝私网/环回/云元数据地址）。
    ///
    /// 所有仓储显式注入，便于服务端与测试复用同一组依赖；分组包装只会增加一层
    /// 无行为收益的间接层。
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        http: HttpClient,
        events: EventBus,
        modules: BuiltinModuleRepo,
        notifications: NotificationChannelRepo,
        webhooks: WebhookRepo,
        sites: SiteRepo,
        site_stats: SiteStatisticRepo,
        media_servers: MediaServerRepo,
    ) -> Self {
        Self {
            http,
            events,
            modules,
            notifications,
            webhooks,
            sites,
            site_stats,
            media_servers,
            allow_private_network: Arc::new(AtomicBool::new(false)),
            worker_tasks: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 登记一个监听器 worker 任务；guard 释放（任务退出或被 abort）时自动递减。
    pub(crate) fn begin_worker_task(&self) -> WorkerTaskGuard {
        self.worker_tasks.fetch_add(1, Ordering::Relaxed);
        WorkerTaskGuard {
            counter: Arc::clone(&self.worker_tasks),
        }
    }

    /// 当前存活的 worker 任务数。
    #[must_use]
    pub fn worker_task_count(&self) -> usize {
        self.worker_tasks.load(Ordering::Relaxed)
    }

    /// 仅测试夹具使用：显式允许访问本地环回 HTTP mock。
    #[doc(hidden)]
    #[must_use]
    pub fn with_allow_private_network_for_tests(self, allow: bool) -> Self {
        self.set_allow_private_network_for_tests(allow);
        self
    }

    /// 读取当前私网放行开关（生产恒为 `false`）。
    #[must_use]
    pub fn allow_private_network(&self) -> bool {
        self.allow_private_network.load(Ordering::Relaxed)
    }

    /// 仅测试夹具使用：共享同一 Arc 的运行时/API 分发器会立即感知该开关。
    #[doc(hidden)]
    pub fn set_allow_private_network_for_tests(&self, allow: bool) {
        self.allow_private_network.store(allow, Ordering::Relaxed);
    }
}

/// 监听器 worker 计数 guard；随任务 future 被 drop/abort 一起释放。
pub(crate) struct WorkerTaskGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for WorkerTaskGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}
