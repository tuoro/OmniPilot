use std::sync::Arc;
use std::time::Duration;

use mp_core::{AppConfig, Error as CoreError, EventBus};
use mp_storage::{BoundedCache, Database, StorageError, SystemConfigRepo, UserRepo};
use thiserror::Error;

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
}

/// 运行期安全与路由配置。
#[derive(Debug, Clone)]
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

/// 所有 HTTP 处理器共享的应用状态。
#[derive(Clone)]
pub struct AppState {
    /// SQLite 数据库句柄。
    pub db: Database,
    /// 用户仓储。
    pub users: UserRepo,
    /// 系统配置仓储。
    pub system_config: SystemConfigRepo,
    /// 有界异步事件总线。
    pub events: EventBus,
    /// 安全与路由配置。
    pub security: Arc<SecurityConfig>,
    /// 统一有界缓存，供后续阶段全局复用。
    pub cache: BoundedCache<String, serde_json::Value>,
}

/// 创建数据目录、解析持久密钥、初始化数据库并装配应用状态。
pub async fn init_state(mut config: AppConfig) -> Result<AppState, ServerError> {
    std::fs::create_dir_all(&config.data_dir)?;
    config.ensure_secrets()?;
    let api_prefix = config.normalized_api_prefix()?;
    let database_url = config.database_url();
    let db = Database::init(&database_url, 2).await?;
    let pool = db.pool().clone();
    let users = UserRepo::new(pool.clone());
    let system_config = SystemConfigRepo::new(pool);
    let secret_key = config.secret_key.clone().ok_or_else(|| {
        CoreError::Config("secret_key was not resolved by ensure_secrets".to_owned())
    })?;
    let resource_secret_key = config.resource_secret_key.clone().ok_or_else(|| {
        CoreError::Config("resource_secret_key was not resolved by ensure_secrets".to_owned())
    })?;
    let cache = BoundedCache::new(config.cache_max_capacity, Duration::from_secs(300));
    let security = Arc::new(SecurityConfig {
        api_prefix,
        secret_key,
        resource_secret_key,
        env_api_token: config.api_token.clone(),
        access_token_expire_minutes: config.access_token_expire_minutes,
        resource_token_expire_seconds: config.resource_token_expire_seconds,
    });
    Ok(AppState {
        db,
        users,
        system_config,
        events: EventBus::default(),
        security,
        cache,
    })
}
