//! 模块统一运行时：`Arc<Inner>` 托管、按需启动、可重载、显式有界停机。

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::context::PluginContext;
use crate::error::PluginError;
use crate::modules::{ModuleRunOutcome, run_media_refresh_listener, run_module_once};
use crate::notifications::run_notifications_listener;
use crate::webhook::run_webhook_dispatcher;

/// 优雅停机等待后台任务退出的有界超时。
pub const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// `abort_all` 之后等待任务真正结束的有界超时（避免不可取消任务阻塞停机）。
pub const RUNTIME_ABORT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

struct RuntimeState {
    generation: CancellationToken,
    webhook_cancel: CancellationToken,
    webhook_running: bool,
    tasks: JoinSet<()>,
}

struct Inner {
    ctx: PluginContext,
    root_cancel: CancellationToken,
    state: Mutex<RuntimeState>,
    running_modules: Arc<StdMutex<HashSet<String>>>,
}

struct RunningModuleGuard {
    running: Arc<StdMutex<HashSet<String>>>,
    id: String,
}

impl Drop for RunningModuleGuard {
    fn drop(&mut self) {
        if let Ok(mut running) = self.running.lock() {
            running.remove(&self.id);
        }
    }
}

fn try_begin_module(
    running: &Arc<StdMutex<HashSet<String>>>,
    id: &str,
) -> Option<RunningModuleGuard> {
    {
        let mut active = running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !active.insert(id.to_owned()) {
            return None;
        }
    }
    Some(RunningModuleGuard {
        running: Arc::clone(running),
        id: id.to_owned(),
    })
}

impl Drop for Inner {
    fn drop(&mut self) {
        // 仅在 Arc<Inner> 的最后一个引用释放时触发；外层 ModuleRuntime 不实现 Drop。
        self.root_cancel.cancel();
        if let Ok(mut state) = self.state.try_lock() {
            state.generation.cancel();
            state.webhook_cancel.cancel();
            state.tasks.abort_all();
        }
    }
}

async fn stop_generation(state: &mut RuntimeState, budget: Duration) {
    state.generation.cancel();
    state.webhook_cancel.cancel();
    state.webhook_running = false;
    let drained = tokio::time::timeout(budget, async {
        while state.tasks.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        state.tasks.abort_all();
        // abort_all 后仍可能有不可取消的阻塞任务；drain 同样有界，不能无限等待。
        let _ = tokio::time::timeout(RUNTIME_ABORT_DRAIN_TIMEOUT, async {
            while state.tasks.join_next().await.is_some() {}
        })
        .await;
    }
}

async fn periodic_module_loop(
    ctx: PluginContext,
    id: String,
    interval_secs: i64,
    cancel: CancellationToken,
    running: Arc<StdMutex<HashSet<String>>>,
) {
    let seconds = u64::try_from(interval_secs.clamp(300, 604_800)).unwrap_or(3600);
    let interval = Duration::from_secs(seconds);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(interval) => {
                let Ok(Some(record)) = ctx.modules.get_by_id(&id).await else {
                    continue;
                };
                // 与 run_now 共用同一 per-module 守卫：手动执行占用时本轮平滑跳过，
                // 绝不并发执行同一模块。
                let Some(_guard) = try_begin_module(&running, &id) else {
                    continue;
                };
                let outcome = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    outcome = run_module_once(&ctx, &record) => outcome,
                };
                let _ = ctx
                    .modules
                    .record_run(&id, &outcome.status, &outcome.summary)
                    .await;
            }
        }
    }
}

/// 统一托管内置模块定时任务、事件监听与 Webhook 分发。
///
/// 外层仅包含 `Arc<Inner>`，克隆共享同一运行时；`Drop` 只实现在 `Inner` 上。
/// 未启用的模块与无启用 Webhook 时不会 spawn 任何后台任务。
#[derive(Clone)]
pub struct ModuleRuntime {
    inner: Arc<Inner>,
}

impl ModuleRuntime {
    /// 启动运行时：初始化五个模块默认行（默认禁用），并只为已启用模块/Webhook 启动任务。
    pub async fn start(ctx: PluginContext) -> Result<Self, PluginError> {
        ctx.modules.ensure_defaults().await?;
        let inner = Arc::new(Inner {
            ctx,
            root_cancel: CancellationToken::new(),
            state: Mutex::new(RuntimeState {
                generation: CancellationToken::new(),
                webhook_cancel: CancellationToken::new(),
                webhook_running: false,
                tasks: JoinSet::new(),
            }),
            running_modules: Arc::new(StdMutex::new(HashSet::new())),
        });
        {
            let mut state = inner.state.lock().await;
            state.generation = inner.root_cancel.child_token();
            state.webhook_cancel = state.generation.child_token();
        }
        spawn_enabled(&inner).await?;
        // 让刚 spawn 的监听器获得一次调度，确保 start 返回时 worker 计数已准确。
        tokio::task::yield_now().await;
        Ok(Self { inner })
    }

    /// 重新读取配置并重建后台任务（模块开关/Webhook 变更后调用）。
    pub async fn reload(&self) -> Result<(), PluginError> {
        if self.inner.root_cancel.is_cancelled() {
            return Ok(());
        }
        let mut state = self.inner.state.lock().await;
        stop_generation(&mut state, RUNTIME_SHUTDOWN_TIMEOUT).await;
        if self.inner.root_cancel.is_cancelled() {
            return Ok(());
        }
        state.generation = self.inner.root_cancel.child_token();
        state.webhook_cancel = state.generation.child_token();
        state.webhook_running = false;
        spawn_into(&self.inner, &mut state).await?;
        drop(state);
        tokio::task::yield_now().await;
        Ok(())
    }

    /// 显式优雅停机：取消全部任务并在有界超时内等待退出，超时后强制 abort。
    pub async fn shutdown(&self) {
        self.inner.root_cancel.cancel();
        let mut state = self.inner.state.lock().await;
        stop_generation(&mut state, RUNTIME_SHUTDOWN_TIMEOUT).await;
    }

    /// 是否已进入停机状态。
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.inner.root_cancel.is_cancelled()
    }

    /// 当前存活的后台任务数量（测试/诊断用）。
    #[doc(hidden)]
    pub async fn active_task_count(&self) -> usize {
        let mut state = self.inner.state.lock().await;
        while state.tasks.try_join_next().is_some() {}
        state.tasks.len() + self.inner.ctx.worker_task_count()
    }

    /// 精准同步 Webhook 分发子任务：仅当启用 Webhook 数量在 0↔非0 之间变化时
    /// 启动或停止 Webhook 监听器，不重启通知/media_refresh 等其他任务。
    pub async fn sync_webhook_listener(&self) -> Result<(), PluginError> {
        if self.inner.root_cancel.is_cancelled() {
            return Ok(());
        }
        // 查询启用数量与启停 listener 必须在同一串行 state 锁内完成，避免并发 CRUD
        // 的旧查询结果在锁外被另一个 sync 覆盖，误关活跃 listener。
        let mut state = self.inner.state.lock().await;
        if self.inner.root_cancel.is_cancelled() {
            return Ok(());
        }
        let has_enabled = !self.inner.ctx.webhooks.list_enabled().await?.is_empty();
        let mut spawned = false;
        if has_enabled && !state.webhook_running {
            let ctx = self.inner.ctx.clone();
            let token = state.generation.child_token();
            state.webhook_cancel = token.clone();
            state.webhook_running = true;
            state.tasks.spawn(async move {
                run_webhook_dispatcher(ctx, token).await;
            });
            spawned = true;
        } else if !has_enabled && state.webhook_running {
            state.webhook_cancel.cancel();
            state.webhook_running = false;
        }
        drop(state);
        if spawned {
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    /// `sync_webhook_listener` 的兼容别名，语义完全相同。
    pub async fn sync_webhooks(&self) -> Result<(), PluginError> {
        self.sync_webhook_listener().await
    }

    /// 手动立即执行一个内置模块（无论当前是否启用），并写回 `last_run_*`。
    pub async fn run_now(&self, id: &str) -> Result<ModuleRunOutcome, PluginError> {
        let Some(record) = self.inner.ctx.modules.get_by_id(id).await? else {
            return Err(PluginError::InvalidInput(format!(
                "unknown builtin module: {id}"
            )));
        };
        let Some(_guard) = try_begin_module(&self.inner.running_modules, id) else {
            return Err(PluginError::Busy(id.to_owned()));
        };
        let outcome = run_module_once(&self.inner.ctx, &record).await;
        self.inner
            .ctx
            .modules
            .record_run(id, &outcome.status, &outcome.summary)
            .await?;
        Ok(outcome)
    }
}

async fn spawn_enabled(inner: &Arc<Inner>) -> Result<(), PluginError> {
    let mut state = inner.state.lock().await;
    spawn_into(inner, &mut state).await
}

async fn spawn_into(inner: &Arc<Inner>, state: &mut RuntimeState) -> Result<(), PluginError> {
    let ctx = inner.ctx.clone();
    let modules = ctx.modules.list_enabled().await?;
    let webhooks = ctx.webhooks.list_enabled().await?;
    let token = state.generation.clone();
    for record in modules {
        match record.id.as_str() {
            "notifications" => {
                let ctx = ctx.clone();
                let cancel = token.clone();
                state
                    .tasks
                    .spawn(async move { run_notifications_listener(ctx, cancel).await });
            }
            "media_refresh" => {
                let ctx = ctx.clone();
                let cancel = token.clone();
                state
                    .tasks
                    .spawn(async move { run_media_refresh_listener(ctx, cancel).await });
            }
            "site_checkin" | "site_stats_sync" | "subtitle_fetch" => {
                let ctx = ctx.clone();
                let id = record.id.clone();
                let interval = record.interval_secs;
                let cancel = token.clone();
                let running = Arc::clone(&inner.running_modules);
                state.tasks.spawn(async move {
                    periodic_module_loop(ctx, id, interval, cancel, running).await;
                });
            }
            _ => {}
        }
    }
    if !webhooks.is_empty() {
        let ctx = ctx.clone();
        let cancel = state.webhook_cancel.clone();
        state.webhook_running = true;
        state.tasks.spawn(async move {
            run_webhook_dispatcher(ctx, cancel).await;
        });
    } else {
        state.webhook_running = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::try_begin_module;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    #[test]
    fn shared_module_guard_blocks_overlap_and_releases_after_drop() {
        let running = Arc::new(Mutex::new(HashSet::new()));
        let first = try_begin_module(&running, "site_checkin").expect("first guard");
        assert!(try_begin_module(&running, "site_checkin").is_none());
        let other = try_begin_module(&running, "site_stats_sync").expect("other module");
        drop(first);
        let second = try_begin_module(&running, "site_checkin").expect("guard released");
        drop(other);
        drop(second);
        assert!(try_begin_module(&running, "site_checkin").is_some());
    }
}
