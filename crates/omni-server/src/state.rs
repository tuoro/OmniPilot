use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use omni_clients::{HttpClient, MediaScraper, ScraperConfig};
use omni_core::{AppConfig, Error as CoreError, EventBus};
use omni_engine::{DownloadService, SearchEngine};
use omni_storage::{
    BoundedCache, CredentialVault, Database, DownloadTaskRepo, DownloaderRepo, MetadataCacheRepo,
    SiteRepo, SiteStatisticRepo, StorageError, SystemSettingsRepo, UserRepo,
};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{Mutex, Semaphore};

use crate::error::ApiError;
use crate::throttle::LoginThrottle;

/// 全局 SSE 流并发上限；超出的流式请求立即返回 429。
pub(crate) const MAX_CONCURRENT_SSE_STREAMS: usize = 16;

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
}

impl fmt::Debug for SecurityConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecurityConfig")
            .field("api_prefix", &self.api_prefix)
            .field("secret_key", &"[REDACTED]")
            .field("resource_secret_key", &"[REDACTED]")
            .field("env_api_token", &"[REDACTED]")
            .field(
                "access_token_expire_minutes",
                &self.access_token_expire_minutes,
            )
            .field(
                "resource_token_expire_seconds",
                &self.resource_token_expire_seconds,
            )
            .finish()
    }
}

/// 所有 HTTP 处理器共享的应用状态。
#[derive(Clone)]
pub struct AppState {
    /// SQLite 数据库句柄。
    pub db: Database,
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
    /// 全局 SSE 并发信号量（上限 16）；满载时流式端点返回 429。
    pub sse_semaphore: Arc<Semaphore>,
    /// SSE 固定墙钟超时（毫秒，默认 120000）；测试可注入较短值验证资源释放。
    pub sse_absolute_timeout_ms: Arc<AtomicU64>,
    /// 串行化 scraper 配置“写库 + 失效缓存 + 原子重载”。
    pub(crate) scraper_config_lock: Arc<Mutex<()>>,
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
    /// 串行化首次初始化。
    pub(crate) initialization_lock: Arc<Mutex<()>>,
    /// 登录失败限流（64 shard）。
    pub(crate) login_throttle: Arc<LoginThrottle>,
    /// 用户不存在时用于恒定时间校验的虚拟哈希。
    pub(crate) dummy_password_hash: Arc<String>,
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

/// 在 Argon2 并发许可下异步计算密码哈希。
pub(crate) async fn hash_password_bounded(
    state: &AppState,
    password: String,
) -> Result<String, ApiError> {
    let permit = state
        .argon2_semaphore
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        omni_storage::hash_password(&password)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)
}

/// 在 Argon2 并发许可下异步校验密码。
pub(crate) async fn verify_password_bounded(
    state: &AppState,
    password: String,
    encoded_hash: String,
) -> Result<bool, ApiError> {
    let permit = state
        .argon2_semaphore
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        omni_storage::verify_password(&password, &encoded_hash)
    })
    .await
    .map_err(ApiError::internal)
}

/// 创建数据目录、解析持久密钥、初始化数据库并装配应用状态。
pub async fn init_state(mut config: AppConfig) -> Result<AppState, ServerError> {
    std::fs::create_dir_all(&config.data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&config.data_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    config.ensure_secrets()?;
    let api_prefix = config.normalized_api_prefix()?;
    let database_url = config.database_url();
    let vault_key = config.vault_key.clone().ok_or_else(|| {
        CoreError::Config("vault_key was not resolved by ensure_secrets".to_owned())
    })?;
    let vault = CredentialVault::from_master_key(vault_key.as_bytes())?;
    let db = Database::init(&database_url, 2).await?;
    db.migrate_credentials(&vault).await?;
    let pool = db.pool().clone();
    let users = UserRepo::new(pool.clone(), vault.clone());
    let system_settings = SystemSettingsRepo::new(pool.clone(), vault.clone());
    let sites = SiteRepo::new(pool.clone(), vault.clone());
    let downloaders = DownloaderRepo::new(pool.clone(), vault);
    let download_tasks = DownloadTaskRepo::new(pool.clone());
    let site_stats = SiteStatisticRepo::new(pool.clone());
    let metadata_cache = MetadataCacheRepo::new(pool);
    let scraper = MediaScraper::new(ScraperConfig::default(), metadata_cache.clone())
        .map_err(|error| ServerError::Client(error.to_string()))?;
    let http = scraper.http_client();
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
    });

    let argon2_semaphore = Arc::new(Semaphore::new(2));
    let dummy_permit = argon2_semaphore
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| CoreError::Config(format!("argon2 semaphore closed: {error}")))?;
    let dummy_password_hash = tokio::task::spawn_blocking(move || {
        let _permit = dummy_permit;
        omni_storage::hash_password("omnipilot-dummy-password-for-timing")
    })
    .await??;

    let state = AppState {
        db,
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
        sse_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_SSE_STREAMS)),
        sse_absolute_timeout_ms: Arc::new(AtomicU64::new(120_000)),
        scraper_config_lock: Arc::new(Mutex::new(())),
        events,
        security,
        cache,
        config_epoch: Arc::new(AtomicU64::new(0)),
        argon2_semaphore,
        initialization_lock: Arc::new(Mutex::new(())),
        login_throttle: Arc::new(LoginThrottle::new()),
        dummy_password_hash: Arc::new(dummy_password_hash),
    };
    crate::scraper_config::reload_scraper_config(&state).await;
    Ok(state)
}

#[cfg(test)]
mod tests {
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
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("secret-key-value"));
        assert!(!rendered.contains("resource-secret-value"));
        assert!(!rendered.contains("env-token-value"));
        assert_eq!(rendered.matches("[REDACTED]").count(), 3);
    }
}
