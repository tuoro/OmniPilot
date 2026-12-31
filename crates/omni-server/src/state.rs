use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use omni_agent::{McpContext, McpService};
use omni_clients::{
    DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY, HttpClient, MediaScraper,
    ScraperConfig,
};
use omni_core::{AppConfig, Error as CoreError, EventBus, PlaybackSessionTracker, TrustedProxies};
use omni_engine::{
    DEFAULT_DEBOUNCE, DEFAULT_SCHEDULER_BATCH, DEFAULT_SCHEDULER_CONCURRENCY,
    DEFAULT_SCHEDULER_TICK, DirectoryWatcher, DownloadService, LibrarySafetyService,
    PlaybackThrottleService, ScrapeService, SearchEngine, SubscriptionScheduler,
    SubscriptionService, TransferService,
};
use omni_music::{MusicClients, MusicService};
use omni_plugin::{ModuleRuntime, PluginContext};
use omni_storage::{
    AbsSessionRepo, AudiobookProgressRepo, BoundedCache, BuiltinModuleRepo, CredentialVault,
    Database, DownloadTaskRepo, DownloaderRepo, EmbySessionRepo, LibraryRepo, McpApiKeyRepo,
    McpAuditRepo, MediaServerRepo, MetadataCacheRepo, NotificationChannelRepo, PlayStateRepo,
    PlaybackThrottleRepo, PriorityProfileRepo, SiteRepo, SiteStatisticRepo, StorageError,
    SubscriptionRepo, SubsonicCredentialRepo, SubsonicStarRepo, SystemSettingsRepo,
    TransferRecordRepo, UserRepo, WatchDirectoryRepo, WebhookRepo,
};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::error::ApiError;
use omni_emby::LoginThrottle;

/// 全局 SSE 流并发上限；超出的流式请求立即返回 429。
pub(crate) const MAX_CONCURRENT_SSE_STREAMS: usize = 16;
/// 单个用户允许同时持有的 SSE 流数量上限。
pub(crate) const MAX_SSE_STREAMS_PER_USER: usize = 4;
/// 自定义规则识别/编译阻塞任务的最大并发数（满载立即 429，不排队）。
pub(crate) const MAX_RECOGNIZE_CONCURRENCY: usize = 4;
/// Argon2 许可等待队列上限（不含正在计算的 2 个许可）。
const MAX_ARGON2_WAITERS: usize = 16;
/// Argon2 许可等待超时。
const ARGON2_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

/// 服务端启动错误。
#[derive(Debug, Error)]
pub enum ServerError {
    /// 配置无效。
    #[error("configuration error: {0}")]
    Config(#[from] CoreError),
    /// 数据库初始化或迁移失败。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 监听或运行期 I/O 失败。
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// 阻塞任务执行失败。
    #[error("blocking task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    /// 外部媒体客户端初始化失败。
    #[error("media client error: {0}")]
    Client(String),
}

/// 设置写入的覆盖语义：`Set` 写入新值（`null` 视为移除），`Remove` 删除该键。
///
/// 配置解析阶段把“本次写入/删除”应用到内存配置后再合并 env fallback，
/// 用于在落库前预构建并校验候选运行态。
#[derive(Debug, Clone)]
pub(crate) enum SettingOverride {
    /// 写入该值；`Value::Null` 等价于移除该键。
    Set(Value),
    /// 删除该键（DELETE 请求）。
    Remove,
}

impl SettingOverride {
    /// 由 PUT 请求体构造：`null` 视为移除。
    pub(crate) fn from_put(value: Value) -> Self {
        if value.is_null() {
            Self::Remove
        } else {
            Self::Set(value)
        }
    }

    /// 把本次覆盖应用到当前存储值。
    pub(crate) fn apply(&self, _stored: Option<Value>) -> Option<Value> {
        match self {
            Self::Set(value) if value.is_null() => None,
            Self::Set(value) => Some(value.clone()),
            Self::Remove => None,
        }
    }
}

/// 运行期安全与路由配置。
#[derive(Clone)]
pub struct SecurityConfig {
    /// 已归一化的 API 挂载前缀。
    pub api_prefix: String,
    /// 访问令牌签名密钥。
    pub secret_key: String,
    /// 资源 Cookie 签名密钥。
    pub resource_secret_key: String,
    /// 环境变量提供的可选 API Token。
    pub env_api_token: Option<String>,
    /// 访问令牌有效分钟数。
    pub access_token_expire_minutes: u64,
    /// 资源 Cookie 有效秒数。
    pub resource_token_expire_seconds: u64,
    /// 可信反向代理集合（默认空集合，不信任任何代理）。
    pub trusted_proxies: TrustedProxies,
}

impl fmt::Debug for SecurityConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecurityConfig")
            .field("api_prefix", &self.api_prefix)
            .field("secret_key", &omni_core::REDACTED)
            .field("resource_secret_key", &omni_core::REDACTED)
            .field("env_api_token", &omni_core::REDACTED)
            .field(
                "access_token_expire_minutes",
                &self.access_token_expire_minutes,
            )
            .field(
                "resource_token_expire_seconds",
                &self.resource_token_expire_seconds,
            )
            .field("trusted_proxies", &self.trusted_proxies)
            .finish()
    }
}

/// 所有 HTTP 处理器共享的应用状态。
#[derive(Clone)]
pub struct AppState {
    /// 进程状态初始化时捕获的启动时刻（用于只读运行时长指标）。
    pub started_at: Instant,
    /// SQLite 数据库句柄。
    pub db: Database,
    /// 托管媒体数据根目录（`{data_dir}/media`，下含 `artwork/` 与 `subtitles/`）。
    pub managed_media_dir: PathBuf,
    /// 用户仓储。
    pub users: UserRepo,
    /// 系统设置仓储（敏感值透明 AEAD 加密）。
    pub system_settings: SystemSettingsRepo,
    /// 持久化元数据缓存仓储（L2）。
    pub metadata_cache: MetadataCacheRepo,
    /// 多源元数据刮削编排器（L1/L2 + SingleFlight + 熔断）。
    pub scraper: MediaScraper,
    /// 站点配置仓储。
    pub sites: SiteRepo,
    /// 站点访问统计仓储。
    pub site_stats: SiteStatisticRepo,
    /// 共享 HTTP 传输层（含按站点流控与熔断）。
    pub http: HttpClient,
    /// 聚合搜索引擎（搜索、流式搜索、种子缓存与站点浏览）。
    pub search: SearchEngine,
    /// 下载器配置仓储（password AEAD 加密落盘）。
    pub downloaders: DownloaderRepo,
    /// 持久化下载任务仓储。
    pub download_tasks: DownloadTaskRepo,
    /// 下载服务（安全拉取 .torrent、推送下载器、实时进度聚合与任务控制）。
    pub downloads: DownloadService,
    /// 媒体服务器配置仓储（API Key AEAD 加密落盘）。
    pub media_servers: MediaServerRepo,
    /// 媒体库根目录与条目仓储。
    pub library: LibraryRepo,
    /// 用户播放状态仓储。
    pub play_states: PlayStateRepo,
    /// Emby 会话仓储（仅持久化令牌摘要）。
    pub emby_sessions: EmbySessionRepo,
    /// Subsonic 隔离凭据仓储（API Key 摘要 + AEAD 加密的隔离 app 密码）。
    pub subsonic_credentials: SubsonicCredentialRepo,
    /// Subsonic 用户收藏仓储。
    pub subsonic_stars: SubsonicStarRepo,
    /// Audiobookshelf Bearer 会话仓储（仅持久化令牌摘要）。
    pub abs_sessions: AbsSessionRepo,
    /// 有声书精确秒级续播进度仓储。
    pub audiobook_progress: AudiobookProgressRepo,
    /// 监控目录配置仓储。
    pub watch_directories: WatchDirectoryRepo,
    /// 转移记录仓储。
    pub transfer_records: TransferRecordRepo,
    /// 订阅仓储。
    pub subscriptions: SubscriptionRepo,
    /// 资源优先级方案仓储。
    pub priority_profiles: PriorityProfileRepo,
    /// 安全原子文件转移服务。
    pub transfers: TransferService,
    /// 独立原地影视刮削服务（API 与 MCP 共享）。
    pub scrape: ScrapeService,
    /// 安全删除/孤儿巡检服务（API 与 MCP 共享）。
    pub library_safety: LibrarySafetyService,
    /// 有界去抖目录监控。
    pub watcher: DirectoryWatcher,
    /// 订阅管理服务。
    pub subscription_service: SubscriptionService,
    /// 有界订阅定时调度器。
    pub subscription_scheduler: SubscriptionScheduler,
    /// 可选四闭环播放智能限速服务（默认关闭，后台 ticker 随状态启动）。
    pub playback_throttle: PlaybackThrottleService,
    /// MCP API Key 仓储。
    pub mcp_keys: McpApiKeyRepo,
    /// MCP 审计日志仓储。
    pub mcp_audit: McpAuditRepo,
    /// 纯原生 MCP 服务。
    pub mcp: McpService,
    /// 内置模块仓储。
    pub modules: BuiltinModuleRepo,
    /// 通知渠道仓储。
    pub notifications: NotificationChannelRepo,
    /// 外部 Webhook 仓储。
    pub webhooks: WebhookRepo,
    /// 音乐库服务（懒加载，无空闲后台任务）。
    pub music: MusicService,
    /// 内置模块/通知/Webhook 统一运行时。
    pub module_runtime: ModuleRuntime,
    /// 插件共享依赖上下文（API 测试通知/Webhook 复用）。
    pub plugin_context: PluginContext,
    /// 全局 SSE 并发信号量（上限 16）；满载时流式端点返回 429。
    pub sse_semaphore: Arc<Semaphore>,
    /// SSE 固定墙钟超时（毫秒，默认 120000）；测试可注入较短值验证资源释放。
    pub sse_absolute_timeout_ms: Arc<AtomicU64>,
    /// 串行化 scraper 配置“预构建校验 + 写库 + 失效缓存 + 不可失败安装”。
    pub(crate) scraper_config_lock: Arc<Mutex<()>>,
    /// 串行化 music 配置“预构建校验 + 写库 + 失效缓存 + 不可失败安装”。
    pub(crate) music_config_lock: Arc<Mutex<()>>,
    /// 有界异步事件总线。
    pub events: EventBus,
    /// 安全与路由配置。
    pub security: Arc<SecurityConfig>,
    /// 统一有界缓存；缓存 `None` 表示设置键缺失，区分于未命中。
    pub cache: BoundedCache<String, Option<Value>>,
    /// 缓存失效代数，用于阻止并发旧值回填。
    pub(crate) config_epoch: Arc<AtomicU64>,
    /// Argon2id 并发上限（2）。
    pub(crate) argon2_semaphore: Arc<Semaphore>,
    /// 正在等待 Argon2 许可的有界等待者数量。
    pub(crate) argon2_waiters: Arc<AtomicUsize>,
    /// 自定义规则编译/识别阻塞任务并发上限（4）。
    pub(crate) recognize_semaphore: Arc<Semaphore>,
    /// 每用户活跃 SSE 流计数（无活跃连接时条目即删除，天然有界）。
    pub(crate) sse_per_user: Arc<std::sync::Mutex<HashMap<i64, usize>>>,
    /// 串行化首次初始化。
    pub(crate) initialization_lock: Arc<Mutex<()>>,
    /// 登录失败限流（单互斥锁，无分片）。
    pub(crate) login_throttle: Arc<LoginThrottle>,
    /// 用户不存在时用于恒定时间校验的虚拟哈希。
    pub(crate) dummy_password_hash: Arc<String>,
}

impl AppState {
    /// 从设置读取音乐刮削配置并原子热替换客户端。
    ///
    /// base URL 非法/指向私网时返回错误并保留旧客户端；凭据不写入日志。
    pub async fn refresh_music_service(&self) -> Result<(), ServerError> {
        let musicbrainz_base = read_music_base_value(
            &self.system_settings,
            "music.musicbrainz_base_url",
            "OMNIPILOT_MUSICBRAINZ_BASE_URL",
        )
        .await?
        .unwrap_or_else(|| "https://musicbrainz.org/ws/2".to_owned());
        let theaudiodb_base = read_music_base_value(
            &self.system_settings,
            "music.theaudiodb_base_url",
            "OMNIPILOT_THEAUDIODB_BASE_URL",
        )
        .await?
        .unwrap_or_else(|| "https://www.theaudiodb.com/api/v1/json".to_owned());
        let theaudiodb_key = read_music_base_value(
            &self.system_settings,
            "music.theaudiodb_api_key",
            "OMNIPILOT_THEAUDIODB_API_KEY",
        )
        .await?;
        let clients = self
            .music
            .prepare_clients(musicbrainz_base, theaudiodb_base, theaudiodb_key)
            .map_err(|error| ServerError::Client(error.to_string()))?;
        self.music.install_clients(clients);
        Ok(())
    }
}

/// 读取音乐设置：存储值非空优先，否则回退环境变量；存储读取错误向上传播。
async fn read_music_base_value(
    repo: &SystemSettingsRepo,
    key: &str,
    env_key: &str,
) -> Result<Option<String>, StorageError> {
    let stored = repo
        .get(key)
        .await?
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty());
    Ok(stored
        .or_else(|| std::env::var(env_key).ok())
        .filter(|value| !value.trim().is_empty()))
}

/// 该设置键变更后是否应触发音乐服务刷新（仅已知 3 个有效配置键）。
pub(crate) fn is_music_setting(key: &str) -> bool {
    matches!(
        key,
        "music.musicbrainz_base_url" | "music.theaudiodb_base_url" | "music.theaudiodb_api_key"
    )
}

async fn read_music_setting_value(
    state: &AppState,
    target_key: &str,
    override_key: &str,
    setting_override: &SettingOverride,
) -> Result<Option<Value>, ApiError> {
    if target_key == override_key {
        // 目标键正被本次 PUT/DELETE 覆盖或移除：跳过旧行读取，损坏密文也可自愈。
        return Ok(setting_override.apply(None));
    }
    state
        .system_settings
        .get(target_key)
        .await
        .map_err(ApiError::internal)
}

/// 第一阶段：在锁内读取当前全部 `music.*` 设置、应用本次覆盖并合并 env fallback，
/// 仅做本地 URL 安全校验与客户端预构建（绝不触网，也不写库）。
///
/// 预构建失败（例如 DELETE/null 后回退到非法/私网 env URL）直接返回 422，
/// 由调用方保证 DB 与运行态均未改变。
pub(crate) async fn prepare_music_update(
    state: &AppState,
    key: &str,
    setting_override: SettingOverride,
) -> Result<MusicClients, ApiError> {
    let env_lookup = |key: &str| std::env::var(key).ok();
    prepare_music_update_with_env(state, key, setting_override, &env_lookup).await
}

/// 可注入环境变量读取的音乐配置预构建入口（生产传 `std::env::var`，测试传假表）。
pub(crate) async fn prepare_music_update_with_env(
    state: &AppState,
    key: &str,
    setting_override: SettingOverride,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Result<MusicClients, ApiError> {
    let musicbrainz_raw =
        read_music_setting_value(state, "music.musicbrainz_base_url", key, &setting_override)
            .await?;
    let theaudiodb_raw =
        read_music_setting_value(state, "music.theaudiodb_base_url", key, &setting_override)
            .await?;
    let api_key_raw =
        read_music_setting_value(state, "music.theaudiodb_api_key", key, &setting_override).await?;
    let musicbrainz_base = music_string_setting(
        musicbrainz_raw,
        "OMNIPILOT_MUSICBRAINZ_BASE_URL",
        env_lookup,
    )
    .unwrap_or_else(|| "https://musicbrainz.org/ws/2".to_owned());
    let theaudiodb_base =
        music_string_setting(theaudiodb_raw, "OMNIPILOT_THEAUDIODB_BASE_URL", env_lookup)
            .unwrap_or_else(|| "https://www.theaudiodb.com/api/v1/json".to_owned());
    let theaudiodb_key =
        music_string_setting(api_key_raw, "OMNIPILOT_THEAUDIODB_API_KEY", env_lookup);
    state
        .music
        .prepare_clients(musicbrainz_base, theaudiodb_base, theaudiodb_key)
        .map_err(|error| crate::api::validation::field_error("body", "value", error.to_string()))
}

fn music_string_setting(
    stored: Option<Value>,
    env_key: &str,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    stored
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env_lookup(env_key))
        .filter(|value| !value.trim().is_empty())
}

/// 读取设置并写入统一有界缓存（只缓存最终值，锁内不做异步 I/O）。
pub async fn get_setting_cached(
    state: &AppState,
    key: &str,
) -> Result<Option<Value>, StorageError> {
    let key_owned = key.to_owned();
    if let Some(cached) = state.cache.get(&key_owned).await {
        return Ok(cached);
    }
    let epoch_before = state.config_epoch.load(Ordering::SeqCst);
    let value = state.system_settings.get(key).await?;
    if state.config_epoch.load(Ordering::SeqCst) == epoch_before {
        state.cache.insert(key_owned.clone(), value.clone()).await;
        if state.config_epoch.load(Ordering::SeqCst) != epoch_before {
            state.cache.invalidate(&key_owned).await;
        }
    }
    Ok(value)
}

/// 使指定设置键缓存失效，并递增全局失效代数以阻止并发旧值回填。
pub async fn invalidate_setting_cache(state: &AppState, key: &str) {
    state.config_epoch.fetch_add(1, Ordering::SeqCst);
    state.cache.invalidate(&key.to_owned()).await;
}

/// 获取 Argon2 许可：先非阻塞尝试，失败后进入有界等待队列（最多 16 个等待者，
/// 单次等待最多 2 秒）；队列满或超时立即返回 429，绝不无界堆积或饿死其它接口。
pub(crate) async fn acquire_argon2_permit(
    state: &AppState,
) -> Result<OwnedSemaphorePermit, ApiError> {
    acquire_bounded_semaphore(&state.argon2_semaphore, &state.argon2_waiters).await
}

/// 有界等待者计数守卫：构造时 CAS 递增，Drop 时归还；覆盖成功、超时、取消与 panic。
struct WaiterGuard<'a>(&'a AtomicUsize);

impl<'a> WaiterGuard<'a> {
    fn try_acquire(waiters: &'a AtomicUsize) -> Option<Self> {
        let mut current = waiters.load(Ordering::SeqCst);
        loop {
            if current >= MAX_ARGON2_WAITERS {
                return None;
            }
            match waiters.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(Self(waiters)),
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn acquire_bounded_semaphore(
    semaphore: &Arc<Semaphore>,
    waiters: &Arc<AtomicUsize>,
) -> Result<OwnedSemaphorePermit, ApiError> {
    if let Ok(permit) = semaphore.clone().try_acquire_owned() {
        return Ok(permit);
    }
    let Some(_waiter) = WaiterGuard::try_acquire(waiters) else {
        return Err(ApiError::rate_limited("服务器繁忙，请稍后再试", Some(1)));
    };
    let result =
        tokio::time::timeout(ARGON2_ACQUIRE_TIMEOUT, semaphore.clone().acquire_owned()).await;
    match result {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(ApiError::rate_limited("服务器繁忙，请稍后再试", Some(1))),
    }
}

/// 单次 Argon2 阻塞任务的防御性总超时。
const PASSWORD_HASH_TIMEOUT: Duration = Duration::from_secs(30);

/// 在 Argon2 并发许可下异步计算密码哈希。
///
/// 拿到许可后启动专用 OS 线程（至多 2 条，空闲时 0 条），完全不占用也不受
/// Tokio `spawn_blocking` 池影响；`permit` 移入线程闭包，计算结束才释放。
pub(crate) async fn hash_password_bounded(
    state: &AppState,
    password: String,
) -> Result<String, ApiError> {
    let permit = acquire_argon2_permit(state).await?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("omni-argon2".to_owned())
        .spawn(move || {
            let _permit = permit;
            let result = omni_storage::hash_password(&password);
            let _ = sender.send(result);
        })
        .map_err(|_| ApiError::internal("argon2 worker thread spawn failed"))?;
    let result = tokio::time::timeout(PASSWORD_HASH_TIMEOUT, receiver)
        .await
        .map_err(|_| ApiError::internal("argon2 hash timed out"))?
        .map_err(|_| ApiError::internal("argon2 hash task failed"))?;
    result.map_err(ApiError::internal)
}

/// 在 Argon2 并发许可下异步校验密码。
///
/// 与哈希一致使用有界专用 OS 线程，彻底隔离 Tokio blocking 池。
pub(crate) async fn verify_password_bounded(
    state: &AppState,
    password: String,
    encoded_hash: String,
) -> Result<bool, ApiError> {
    let permit = acquire_argon2_permit(state).await?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("omni-argon2".to_owned())
        .spawn(move || {
            let _permit = permit;
            let result = omni_storage::verify_password(&password, &encoded_hash);
            let _ = sender.send(result);
        })
        .map_err(|_| ApiError::internal("argon2 worker thread spawn failed"))?;
    tokio::time::timeout(PASSWORD_HASH_TIMEOUT, receiver)
        .await
        .map_err(|_| ApiError::internal("argon2 verification timed out"))?
        .map_err(|_| ApiError::internal("argon2 verification task failed"))
}

/// 每用户 SSE 并发槽位守卫；Drop 时归还计数，计数归零即删除条目。
pub(crate) struct SseUserSlotGuard {
    slots: Arc<std::sync::Mutex<HashMap<i64, usize>>>,
    user_id: i64,
}

impl SseUserSlotGuard {
    pub(crate) fn acquire(state: &AppState, user_id: i64) -> Result<Self, ApiError> {
        let mut slots = state
            .sse_per_user
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = slots.entry(user_id).or_insert(0);
        if *count >= MAX_SSE_STREAMS_PER_USER {
            return Err(ApiError::rate_limited(
                "SSE 并发连接数已达上限，请稍后重试",
                Some(1),
            ));
        }
        *count += 1;
        Ok(Self {
            slots: Arc::clone(&state.sse_per_user),
            user_id,
        })
    }
}

impl Drop for SseUserSlotGuard {
    fn drop(&mut self) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = slots.get_mut(&self.user_id) {
            if *count <= 1 {
                slots.remove(&self.user_id);
            } else {
                *count -= 1;
            }
        }
    }
}

/// 创建数据目录、解析持久密钥、初始化数据库并装配应用状态。
pub async fn init_state(mut config: AppConfig) -> Result<AppState, ServerError> {
    let started_at = Instant::now();
    std::fs::create_dir_all(&config.data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&config.data_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let managed_media_dir = config.data_dir.join("media");
    omni_emby::ensure_managed_dirs(&managed_media_dir).map_err(std::io::Error::other)?;
    config.ensure_secrets()?;
    let api_prefix = config.normalized_api_prefix()?;
    let database_url = config.database_url();
    let vault_key = config.vault_key.clone().ok_or_else(|| {
        CoreError::Config("vault_key was not resolved by ensure_secrets".to_owned())
    })?;
    let vault = CredentialVault::from_master_key(vault_key.as_bytes())?;
    let db = Database::init(&database_url, 4).await?;
    db.migrate_credentials(&vault).await?;
    let pools = db.pools();
    let library = LibraryRepo::new(pools.clone());
    let play_states = PlayStateRepo::new(pools.clone());
    let emby_sessions = EmbySessionRepo::new(pools.clone());
    let subsonic_credentials = SubsonicCredentialRepo::new(pools.clone(), vault.clone());
    let subsonic_stars = SubsonicStarRepo::new(pools.clone());
    let abs_sessions = AbsSessionRepo::new(pools.clone());
    let audiobook_progress = AudiobookProgressRepo::new(pools.clone());
    let users = UserRepo::new(pools.clone(), vault.clone());
    let system_settings = SystemSettingsRepo::new(pools.clone(), vault.clone());
    let sites = SiteRepo::new(pools.clone(), vault.clone());
    let downloaders = DownloaderRepo::new(pools.clone(), vault.clone());
    let media_servers = MediaServerRepo::new(pools.clone(), vault.clone());
    let watch_directories = WatchDirectoryRepo::new(pools.clone());
    let transfer_records = TransferRecordRepo::new(pools.clone());
    let subscriptions = SubscriptionRepo::new(pools.clone());
    let priority_profiles = PriorityProfileRepo::new(pools.clone());
    priority_profiles.ensure_defaults().await?;
    let download_tasks = DownloadTaskRepo::new(pools.clone());
    let site_stats = SiteStatisticRepo::new(pools.clone());
    let mcp_keys = McpApiKeyRepo::new(pools.clone());
    let mcp_audit = McpAuditRepo::new(pools.clone());
    let modules = BuiltinModuleRepo::new(pools.clone(), vault.clone());
    let notification_channels = NotificationChannelRepo::new(pools.clone(), vault.clone());
    let webhooks = WebhookRepo::new(pools.clone(), vault.clone());
    let metadata_cache = MetadataCacheRepo::new(pools.clone());
    // 组合根显式构造全进程唯一的共享 HttpClient；所有子系统注入同一实例。
    let http = HttpClient::new(DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY)
        .map_err(|error| ServerError::Client(error.to_string()))?;
    let scraper = MediaScraper::with_http_client(
        ScraperConfig::default(),
        metadata_cache.clone(),
        http.clone(),
    )
    .map_err(|error| ServerError::Client(error.to_string()))?;
    let search = SearchEngine::new(
        http.clone(),
        sites.clone(),
        site_stats.clone(),
        scraper.clone(),
    );
    let events = EventBus::default();
    let downloads = DownloadService::new(
        http.clone(),
        downloaders.clone(),
        download_tasks.clone(),
        sites.clone(),
        search.torrent_cache().clone(),
        events.clone(),
    );
    let transfers = TransferService::new(
        watch_directories.clone(),
        transfer_records.clone(),
        media_servers.clone(),
        scraper.clone(),
        http.clone(),
        events.clone(),
    );
    let watcher = DirectoryWatcher::new(
        watch_directories.clone(),
        transfers.clone(),
        DEFAULT_DEBOUNCE,
    );
    let scrape = ScrapeService::new(
        library.clone(),
        watch_directories.clone(),
        scraper.clone(),
        http.clone(),
    )
    .with_managed_media_dir(managed_media_dir.clone())
    .with_downloaders(downloaders.clone());
    let library_safety = LibrarySafetyService::new(
        http.clone(),
        downloaders.clone(),
        library.clone(),
        managed_media_dir.clone(),
    );
    let subscription_service = SubscriptionService::new(
        subscriptions.clone(),
        users.clone(),
        downloaders.clone(),
        media_servers.clone(),
        search.clone(),
        downloads.clone(),
        http.clone(),
        events.clone(),
        priority_profiles.clone(),
    );
    let subscription_scheduler = SubscriptionScheduler::new(
        subscription_service.clone(),
        DEFAULT_SCHEDULER_TICK,
        DEFAULT_SCHEDULER_BATCH,
        DEFAULT_SCHEDULER_CONCURRENCY,
    );
    let playback_throttle = PlaybackThrottleService::new(
        PlaybackThrottleRepo::new(pools.clone()),
        downloaders.clone(),
        http.clone(),
        PlaybackSessionTracker::new(),
    );
    if let Err(error) = playback_throttle.recover_stale_throttles().await {
        tracing::warn!("playback throttle startup recovery failed: {error}");
    }
    let musicbrainz_base = read_music_base_value(
        &system_settings,
        "music.musicbrainz_base_url",
        "OMNIPILOT_MUSICBRAINZ_BASE_URL",
    )
    .await?
    .unwrap_or_else(|| "https://musicbrainz.org/ws/2".to_owned());
    let theaudiodb_base = read_music_base_value(
        &system_settings,
        "music.theaudiodb_base_url",
        "OMNIPILOT_THEAUDIODB_BASE_URL",
    )
    .await?
    .unwrap_or_else(|| "https://www.theaudiodb.com/api/v1/json".to_owned());
    let theaudiodb_key = read_music_base_value(
        &system_settings,
        "music.theaudiodb_api_key",
        "OMNIPILOT_THEAUDIODB_API_KEY",
    )
    .await?;
    let allow_private_music = [
        "OMNIPILOT_ALLOW_PRIVATE_MUSIC_NETWORK",
        "OMNIPILOT_MUSIC_ALLOW_PRIVATE_NETWORK",
    ]
    .iter()
    .any(|name| std::env::var(name).ok().as_deref() == Some("1"));
    omni_music::validate_music_base_url(&musicbrainz_base, allow_private_music)
        .map_err(|error| ServerError::Config(CoreError::Config(error.to_string())))?;
    omni_music::validate_music_base_url(&theaudiodb_base, allow_private_music)
        .map_err(|error| ServerError::Config(CoreError::Config(error.to_string())))?;
    let music = MusicService::new(
        http.clone(),
        musicbrainz_base,
        theaudiodb_base,
        theaudiodb_key,
        metadata_cache.clone(),
    );
    if allow_private_music {
        music.set_allow_private_network_for_tests(true);
    }
    let plugin_ctx = PluginContext::new(
        http.clone(),
        events.clone(),
        modules.clone(),
        notification_channels.clone(),
        webhooks.clone(),
        sites.clone(),
        site_stats.clone(),
        media_servers.clone(),
    );
    let module_runtime = ModuleRuntime::start(plugin_ctx.clone())
        .await
        .map_err(|error| ServerError::Client(error.to_string()))?;
    let mcp_tools = McpContext {
        scraper: scraper.clone(),
        search: search.clone(),
        downloads: downloads.clone(),
        subscriptions: subscription_service.clone(),
        transfers: transfer_records.clone(),
        music: music.clone(),
        priority_profiles: priority_profiles.clone(),
        scrape: scrape.clone(),
        library_safety: library_safety.clone(),
    };
    let mcp = McpService::new(
        users.clone(),
        mcp_keys.clone(),
        mcp_audit.clone(),
        mcp_tools,
    );
    let secret_key = config.secret_key.clone().ok_or_else(|| {
        CoreError::Config("secret_key was not resolved by ensure_secrets".to_owned())
    })?;
    let resource_secret_key = config.resource_secret_key.clone().ok_or_else(|| {
        CoreError::Config("resource_secret_key was not resolved by ensure_secrets".to_owned())
    })?;
    let cache = BoundedCache::new(config.config_cache_max_capacity, Duration::from_secs(300));
    let security = Arc::new(SecurityConfig {
        api_prefix,
        secret_key,
        resource_secret_key,
        env_api_token: config.api_token.clone(),
        access_token_expire_minutes: config.access_token_expire_minutes,
        resource_token_expire_seconds: config.resource_token_expire_seconds,
        trusted_proxies: config.trusted_proxies.clone(),
    });

    let argon2_semaphore = Arc::new(Semaphore::new(2));
    let dummy_permit = argon2_semaphore
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| CoreError::Config(format!("argon2 semaphore closed: {error}")))?;
    let (dummy_sender, dummy_receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("omni-argon2".to_owned())
        .spawn(move || {
            let _permit = dummy_permit;
            let _ = dummy_sender.send(omni_storage::hash_password(
                "omnipilot-dummy-password-for-timing",
            ));
        })
        .map_err(|error| {
            CoreError::Config(format!("argon2 worker thread spawn failed: {error}"))
        })?;
    let dummy_password_hash = tokio::time::timeout(PASSWORD_HASH_TIMEOUT, dummy_receiver)
        .await
        .map_err(|_| CoreError::Config("argon2 hash timed out".to_owned()))?
        .map_err(|_| CoreError::Config("argon2 hash task failed".to_owned()))??;

    let state = AppState {
        started_at,
        db,
        managed_media_dir,
        users,
        system_settings,
        metadata_cache,
        scraper,
        sites,
        site_stats,
        http,
        search,
        downloaders,
        download_tasks,
        downloads,
        media_servers,
        library,
        play_states,
        emby_sessions,
        subsonic_credentials,
        subsonic_stars,
        abs_sessions,
        audiobook_progress,
        watch_directories,
        transfer_records,
        subscriptions,
        priority_profiles,
        transfers,
        scrape,
        library_safety,
        watcher,
        subscription_service,
        subscription_scheduler,
        playback_throttle,
        mcp_keys,
        mcp_audit,
        mcp,
        modules,
        notifications: notification_channels,
        webhooks,
        music,
        module_runtime,
        plugin_context: plugin_ctx,
        sse_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SSE_STREAMS)),
        sse_absolute_timeout_ms: Arc::new(AtomicU64::new(120_000)),
        scraper_config_lock: Arc::new(Mutex::new(())),
        music_config_lock: Arc::new(Mutex::new(())),
        events,
        security,
        cache,
        config_epoch: Arc::new(AtomicU64::new(0)),
        argon2_semaphore,
        argon2_waiters: Arc::new(AtomicUsize::new(0)),
        recognize_semaphore: Arc::new(Semaphore::new(MAX_RECOGNIZE_CONCURRENCY)),
        sse_per_user: Arc::new(std::sync::Mutex::new(HashMap::new())),
        initialization_lock: Arc::new(Mutex::new(())),
        login_throttle: Arc::new(LoginThrottle::new()),
        dummy_password_hash: Arc::new(dummy_password_hash),
    };
    crate::scraper_config::reload_scraper_config(&state).await;
    if let Err(error) = state.watcher.reload().await {
        tracing::warn!("watcher initial reload failed: {error}");
    }
    state.subscription_scheduler.start();
    state.playback_throttle.start();
    Ok(state)
}

#[cfg(test)]
mod tests {
    use omni_core::TrustedProxies;

    use super::SecurityConfig;

    #[test]
    fn security_config_debug_redacts_credentials() {
        let config = SecurityConfig {
            api_prefix: "/api/v1".to_owned(),
            secret_key: "secret-key-value".to_owned(),
            resource_secret_key: "resource-secret-value".to_owned(),
            env_api_token: Some("env-token-value".to_owned()),
            access_token_expire_minutes: 60,
            resource_token_expire_seconds: 90,
            trusted_proxies: TrustedProxies::empty(),
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("secret-key-value"));
        assert!(!rendered.contains("resource-secret-value"));
        assert!(!rendered.contains("env-token-value"));
        assert_eq!(rendered.matches("[REDACTED]").count(), 3);
    }
    #[tokio::test]
    async fn argon2_wait_queue_is_bounded_and_rejects_overflow() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use axum::http::StatusCode;
        use tokio::sync::Semaphore;

        use super::{MAX_ARGON2_WAITERS, acquire_bounded_semaphore};

        let semaphore = Arc::new(Semaphore::new(2));
        let waiters = Arc::new(AtomicUsize::new(0));
        let held_one = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("first permit");
        let held_two = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("second permit");
        let mut tasks = Vec::new();
        for _ in 0..MAX_ARGON2_WAITERS {
            let semaphore = Arc::clone(&semaphore);
            let waiters = Arc::clone(&waiters);
            tasks.push(tokio::spawn(async move {
                acquire_bounded_semaphore(&semaphore, &waiters).await
            }));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(waiters.load(Ordering::SeqCst), MAX_ARGON2_WAITERS);
        let error = acquire_bounded_semaphore(&semaphore, &waiters)
            .await
            .expect_err("overflow waiter must be rejected immediately");
        assert_eq!(error.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(waiters.load(Ordering::SeqCst), MAX_ARGON2_WAITERS);
        drop(held_one);
        drop(held_two);
        for task in tasks {
            let permit = task
                .await
                .expect("waiter task joins")
                .expect("queued waiter acquires a permit");
            drop(permit);
        }
        assert_eq!(waiters.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn aborted_argon2_waiters_return_all_permits_and_allow_new_requests() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use tokio::sync::Semaphore;

        use super::{MAX_ARGON2_WAITERS, acquire_bounded_semaphore};

        let semaphore = Arc::new(Semaphore::new(2));
        let waiters = Arc::new(AtomicUsize::new(0));
        let held_one = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("first permit");
        let held_two = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("second permit");
        let mut tasks = Vec::new();
        for _ in 0..MAX_ARGON2_WAITERS {
            let semaphore = Arc::clone(&semaphore);
            let waiters = Arc::clone(&waiters);
            tasks.push(tokio::spawn(async move {
                acquire_bounded_semaphore(&semaphore, &waiters).await
            }));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            waiters.load(Ordering::SeqCst),
            MAX_ARGON2_WAITERS,
            "all queued waiters must be counted"
        );

        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        assert_eq!(
            waiters.load(Ordering::SeqCst),
            0,
            "aborted waiters must return their counter via Drop"
        );

        drop(held_one);
        drop(held_two);
        let permit = tokio::time::timeout(
            Duration::from_millis(200),
            acquire_bounded_semaphore(&semaphore, &waiters),
        )
        .await
        .expect("new request must not be blocked by leaked waiters")
        .expect("new request acquires a released permit");
        drop(permit);
        assert_eq!(waiters.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn music_invalid_env_fallback_rejects_without_db_runtime_or_event_changes() {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::{SystemTime, UNIX_EPOCH};

        use axum::http::StatusCode;
        use omni_core::AppConfig;
        use serde_json::{Value, json};

        use super::{
            SettingOverride, get_setting_cached, init_state, prepare_music_update_with_env,
        };

        struct TestDir(PathBuf);
        impl TestDir {
            fn new(label: &str) -> Self {
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("system clock")
                    .as_nanos();
                let path = std::env::temp_dir().join(format!(
                    "omnipilot-state-{label}-{}-{nanos}",
                    std::process::id()
                ));
                std::fs::create_dir_all(&path).expect("temp dir");
                Self(path)
            }
        }
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = TestDir::new("music-env-fallback");
        let config = AppConfig {
            data_dir: dir.0.clone(),
            secret_key: Some("state-env-test-secret-key-0123456789".to_owned()),
            resource_secret_key: Some("state-env-test-resource-key-0123456789".to_owned()),
            vault_key: Some("state-env-test-vault-key-0123456789".to_owned()),
            config_cache_max_capacity: 64,
            ..AppConfig::default()
        };
        let state = init_state(config).await.expect("state initializes");

        for (key, baseline, env_key) in [
            (
                "music.musicbrainz_base_url",
                "https://example.com/musicbrainz",
                "OMNIPILOT_MUSICBRAINZ_BASE_URL",
            ),
            (
                "music.theaudiodb_base_url",
                "https://example.com/audiodb",
                "OMNIPILOT_THEAUDIODB_BASE_URL",
            ),
        ] {
            state
                .system_settings
                .set(key, &json!(baseline))
                .await
                .expect("seed baseline");
            state
                .refresh_music_service()
                .await
                .expect("refresh baseline");
            let cached_before = get_setting_cached(&state, key)
                .await
                .expect("cached setting")
                .expect("value");
            assert_eq!(
                state.cache.get(&key.to_owned()).await,
                Some(Some(cached_before.clone())),
                "baseline music setting must be cached"
            );
            let mb_before = state.music.musicbrainz();
            let ad_before = state.music.theaudiodb();
            let mut events = state.events.subscribe();
            let env_lookup =
                |lookup_key: &str| (lookup_key == env_key).then(|| "file:///etc/passwd".to_owned());
            let error =
                prepare_music_update_with_env(&state, key, SettingOverride::Remove, &env_lookup)
                    .await
                    .expect_err("invalid env fallback must reject");
            assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY, "{key}");
            assert_eq!(
                state
                    .system_settings
                    .get(key)
                    .await
                    .expect("db")
                    .expect("value"),
                json!(baseline),
                "rejected music env fallback must not change DB for {key}"
            );
            assert_eq!(
                state.cache.get(&key.to_owned()).await,
                Some(Some(cached_before)),
                "rejected music env fallback must not invalidate cache for {key}"
            );
            assert!(
                Arc::ptr_eq(&mb_before, &state.music.musicbrainz()),
                "rejected music env fallback must keep MusicBrainz snapshot for {key}"
            );
            assert!(
                Arc::ptr_eq(&ad_before, &state.music.theaudiodb()),
                "rejected music env fallback must keep TheAudioDB snapshot for {key}"
            );
            while let Ok(event) = events.try_recv() {
                if event.event_type == omni_core::OmniEvent::SettingsUpdated {
                    assert_ne!(
                        event.data.get("key").and_then(Value::as_str),
                        Some(key),
                        "rejected music env fallback must not publish settings_updated for {key}"
                    );
                }
            }
        }
    }
}
