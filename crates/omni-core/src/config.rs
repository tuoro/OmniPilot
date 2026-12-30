use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::error::{Error, Result};
use crate::proxy::TrustedProxies;

const DEFAULT_HOST: &str = "0.0.0.0";
const DEFAULT_PORT: u16 = 3001;
const DEFAULT_EMBY_BIND: &str = "0.0.0.0:8096";
const DEFAULT_SUBSONIC_BIND: &str = "0.0.0.0:4533";
const DEFAULT_ABS_BIND: &str = "0.0.0.0:13378";
const DEFAULT_DATA_DIR: &str = "./data";
const DEFAULT_API_PREFIX: &str = "/api/v1";
const DEFAULT_ACCESS_TOKEN_EXPIRE_MINUTES: u64 = 11_520;
const DEFAULT_RESOURCE_TOKEN_EXPIRE_SECONDS: u64 = 1_800;
const DEFAULT_CACHE_MAX_CAPACITY: u64 = 2_048;
const SECRET_FILE_NAME: &str = ".secret_key";
const RESOURCE_SECRET_FILE_NAME: &str = ".resource_secret_key";
const VAULT_KEY_FILE_NAME: &str = ".vault_key";
const GENERATED_SECRET_MIN_LENGTH: usize = 32;
const GENERATED_SECRET_BYTES: usize = 32;
const EXPLICIT_SECRET_MIN_BYTES: usize = 32;
const EXPLICIT_API_TOKEN_MIN_CHARS: usize = 16;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 应用运行所需的核心配置。
///
/// 默认值与 `OMNIPILOT_*` 环境变量一一对应；`secret_key`、
/// `resource_secret_key` 与数据库凭据加密主密钥 `vault_key` 未显式提供时由
/// [`AppConfig::ensure_secrets`] 使用 CSPRNG 生成并持久化到数据目录，重启后保持不变。
#[derive(Clone, PartialEq, Eq)]
pub struct AppConfig {
    /// 监听地址，`OMNIPILOT_HOST`，默认 `0.0.0.0`。
    pub host: String,
    /// 监听端口，`OMNIPILOT_PORT`，默认 `3001`；`0` 表示由系统分配临时端口。
    pub port: u16,
    /// 运行期数据目录，`OMNIPILOT_DATA_DIR`，默认 `./data`。
    pub data_dir: PathBuf,
    /// HTTP API 挂载前缀，`OMNIPILOT_API_PREFIX`，默认 `/api/v1`。
    pub api_prefix: String,
    /// 可选数据库 URL 覆盖，`OMNIPILOT_DB_URL`；默认使用 `{data_dir}/omnipilot.db`。
    pub db_url: Option<String>,
    /// JWT 签名密钥，`OMNIPILOT_SECRET_KEY`；未提供时由 [`Self::ensure_secrets`] 生成。
    pub secret_key: Option<String>,
    /// 资源 Cookie 签名密钥，`OMNIPILOT_RESOURCE_SECRET_KEY`；未提供时由 [`Self::ensure_secrets`] 生成。
    pub resource_secret_key: Option<String>,
    /// 数据库凭据静态加密主密钥，`OMNIPILOT_VAULT_KEY`；未提供时由
    /// [`Self::ensure_secrets`] 使用 32 字节 CSPRNG 生成并持久化到
    /// `{data_dir}/.vault_key`（`0600`）。与 JWT `secret_key` 彻底隔离。
    pub vault_key: Option<String>,
    /// 可选环境变量 API Token，`OMNIPILOT_API_TOKEN`。
    pub api_token: Option<String>,
    /// 访问令牌有效分钟数，`OMNIPILOT_ACCESS_TOKEN_EXPIRE_MINUTES`，默认 `11520`。
    pub access_token_expire_minutes: u64,
    /// 资源 Cookie 有效秒数，`OMNIPILOT_RESOURCE_TOKEN_EXPIRE_SECONDS`，默认 `1800`。
    pub resource_token_expire_seconds: u64,
    /// 全局有界缓存最大容量，`OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY`，默认 `2048`。
    pub config_cache_max_capacity: u64,
    /// 可信反向代理集合，`OMNIPILOT_TRUSTED_PROXIES`；默认空集合（不信任任何代理）。
    pub trusted_proxies: TrustedProxies,
    /// 是否启用内置 Emby Direct Play 独立监听，`OMNIPILOT_EMBY_ENABLED`，默认 `false`。
    pub emby_enabled: bool,
    /// 内置 Emby 独立监听地址，`OMNIPILOT_EMBY_BIND`，默认 `0.0.0.0:8096`。
    pub emby_bind: String,
    /// 是否启用内置 OpenSubsonic 独立监听，`OMNIPILOT_SUBSONIC_ENABLED`，默认 `false`。
    pub subsonic_enabled: bool,
    /// 内置 OpenSubsonic 独立监听地址，`OMNIPILOT_SUBSONIC_BIND`，默认 `0.0.0.0:4533`。
    pub subsonic_bind: String,
    /// 是否启用内置 Audiobookshelf 独立监听，`OMNIPILOT_ABS_ENABLED`，默认 `false`。
    pub abs_enabled: bool,
    /// 内置 Audiobookshelf 独立监听地址，`OMNIPILOT_ABS_BIND`，默认 `0.0.0.0:13378`。
    pub abs_bind: String,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("data_dir", &self.data_dir)
            .field("api_prefix", &self.api_prefix)
            .field("db_url", &crate::REDACTED)
            .field("secret_key", &crate::REDACTED)
            .field("resource_secret_key", &crate::REDACTED)
            .field("vault_key", &crate::REDACTED)
            .field("api_token", &crate::REDACTED)
            .field(
                "access_token_expire_minutes",
                &self.access_token_expire_minutes,
            )
            .field(
                "resource_token_expire_seconds",
                &self.resource_token_expire_seconds,
            )
            .field("config_cache_max_capacity", &self.config_cache_max_capacity)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("emby_enabled", &self.emby_enabled)
            .field("emby_bind", &self.emby_bind)
            .field("subsonic_enabled", &self.subsonic_enabled)
            .field("subsonic_bind", &self.subsonic_bind)
            .field("abs_enabled", &self.abs_enabled)
            .field("abs_bind", &self.abs_bind)
            .finish()
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            api_prefix: DEFAULT_API_PREFIX.to_owned(),
            db_url: None,
            secret_key: None,
            resource_secret_key: None,
            vault_key: None,
            api_token: None,
            access_token_expire_minutes: DEFAULT_ACCESS_TOKEN_EXPIRE_MINUTES,
            resource_token_expire_seconds: DEFAULT_RESOURCE_TOKEN_EXPIRE_SECONDS,
            config_cache_max_capacity: DEFAULT_CACHE_MAX_CAPACITY,
            trusted_proxies: TrustedProxies::empty(),
            emby_enabled: false,
            emby_bind: DEFAULT_EMBY_BIND.to_owned(),
            subsonic_enabled: false,
            subsonic_bind: DEFAULT_SUBSONIC_BIND.to_owned(),
            abs_enabled: false,
            abs_bind: DEFAULT_ABS_BIND.to_owned(),
        }
    }
}

impl AppConfig {
    /// 从进程环境变量加载配置，未设置的项采用默认值。
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// 从自定义取值函数加载配置，便于测试与嵌入场景复用。
    ///
    /// 空白值视为未设置；数值、时长与 API 前缀在加载时校验。
    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let value = |key: &str| {
            lookup(key)
                .map(|raw| raw.trim().to_owned())
                .filter(|raw| !raw.is_empty())
        };

        let host = value("OMNIPILOT_HOST").unwrap_or_else(|| DEFAULT_HOST.to_owned());
        let port = parse_port(value("OMNIPILOT_PORT"))?.unwrap_or(DEFAULT_PORT);
        let data_dir = value("OMNIPILOT_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
        let api_prefix =
            value("OMNIPILOT_API_PREFIX").unwrap_or_else(|| DEFAULT_API_PREFIX.to_owned());
        let access_token_expire_minutes = parse_positive_u64(
            "OMNIPILOT_ACCESS_TOKEN_EXPIRE_MINUTES",
            value("OMNIPILOT_ACCESS_TOKEN_EXPIRE_MINUTES"),
        )?
        .unwrap_or(DEFAULT_ACCESS_TOKEN_EXPIRE_MINUTES);
        let resource_token_expire_seconds = parse_positive_u64(
            "OMNIPILOT_RESOURCE_TOKEN_EXPIRE_SECONDS",
            value("OMNIPILOT_RESOURCE_TOKEN_EXPIRE_SECONDS"),
        )?
        .unwrap_or(DEFAULT_RESOURCE_TOKEN_EXPIRE_SECONDS);
        let config_cache_max_capacity = parse_positive_u64(
            "OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY",
            value("OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY"),
        )?
        .unwrap_or(DEFAULT_CACHE_MAX_CAPACITY);

        let trusted_proxies = match lookup("OMNIPILOT_TRUSTED_PROXIES") {
            Some(raw) => TrustedProxies::parse(&raw)?,
            None => TrustedProxies::empty(),
        };
        let emby_enabled = match value("OMNIPILOT_EMBY_ENABLED") {
            Some(raw) => parse_bool("OMNIPILOT_EMBY_ENABLED", &raw)?,
            None => false,
        };
        let emby_bind =
            value("OMNIPILOT_EMBY_BIND").unwrap_or_else(|| DEFAULT_EMBY_BIND.to_owned());
        if emby_enabled {
            validate_bind("OMNIPILOT_EMBY_BIND", &emby_bind)?;
        }
        let subsonic_enabled = match value("OMNIPILOT_SUBSONIC_ENABLED") {
            Some(raw) => parse_bool("OMNIPILOT_SUBSONIC_ENABLED", &raw)?,
            None => false,
        };
        let subsonic_bind =
            value("OMNIPILOT_SUBSONIC_BIND").unwrap_or_else(|| DEFAULT_SUBSONIC_BIND.to_owned());
        if subsonic_enabled {
            validate_bind("OMNIPILOT_SUBSONIC_BIND", &subsonic_bind)?;
        }
        let abs_enabled = match value("OMNIPILOT_ABS_ENABLED") {
            Some(raw) => parse_bool("OMNIPILOT_ABS_ENABLED", &raw)?,
            None => false,
        };
        let abs_bind = value("OMNIPILOT_ABS_BIND").unwrap_or_else(|| DEFAULT_ABS_BIND.to_owned());
        if abs_enabled {
            validate_bind("OMNIPILOT_ABS_BIND", &abs_bind)?;
        }
        let config = Self {
            host,
            port,
            data_dir,
            api_prefix,
            db_url: value("OMNIPILOT_DB_URL"),
            secret_key: value("OMNIPILOT_SECRET_KEY"),
            resource_secret_key: value("OMNIPILOT_RESOURCE_SECRET_KEY"),
            vault_key: value("OMNIPILOT_VAULT_KEY"),
            api_token: value("OMNIPILOT_API_TOKEN"),
            access_token_expire_minutes,
            resource_token_expire_seconds,
            config_cache_max_capacity,
            trusted_proxies,
            emby_enabled,
            emby_bind,
            subsonic_enabled,
            subsonic_bind,
            abs_enabled,
            abs_bind,
        };
        validate_explicit_credentials(&config)?;
        config.normalized_api_prefix()?;
        Ok(config)
    }

    /// 确保 JWT、资源 Cookie 签名密钥与数据库凭据加密主密钥已就绪。
    ///
    /// 显式配置的密钥原样保留；缺失的密钥会从数据目录读取，不存在时使用
    /// CSPRNG 生成 32 字节随机值（base64url 持久化）并以 `0600` 权限原子写入
    /// 独立文件（`.secret_key` / `.resource_secret_key` / `.vault_key`），
    /// 保证重启后不失效。
    pub fn ensure_secrets(&mut self) -> Result<()> {
        validate_explicit_credentials(self)?;
        if self.secret_key.is_none() {
            self.secret_key = Some(load_or_create_secret(
                &self.data_dir.join(SECRET_FILE_NAME),
            )?);
        }
        if self.resource_secret_key.is_none() {
            self.resource_secret_key = Some(load_or_create_secret(
                &self.data_dir.join(RESOURCE_SECRET_FILE_NAME),
            )?);
        }
        if self.vault_key.is_none() {
            self.vault_key = Some(load_or_create_secret(
                &self.data_dir.join(VAULT_KEY_FILE_NAME),
            )?);
        }
        validate_resolved_credentials(self)?;
        Ok(())
    }

    /// 返回实际使用的数据库 URL。
    ///
    /// 未显式设置 `db_url` 时返回 `sqlite://{data_dir}/omnipilot.db`。
    #[must_use]
    pub fn database_url(&self) -> String {
        match &self.db_url {
            Some(url) => url.clone(),
            None => format!(
                "sqlite://{}",
                self.data_dir.join("omnipilot.db").to_string_lossy()
            ),
        }
    }

    /// 校验并归一化 API 前缀（去除末尾 `/`）。
    pub fn normalized_api_prefix(&self) -> Result<String> {
        let prefix = self.api_prefix.trim().trim_end_matches('/');
        if prefix.is_empty() || !prefix.starts_with('/') {
            return Err(Error::Config(
                "api_prefix must start with '/' and must not be '/'".to_owned(),
            ));
        }
        Ok(prefix.to_owned())
    }
}

fn parse_bool(key: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(Error::Config(format!(
            "{key} must be a boolean (true/false/1/0)"
        ))),
    }
}

fn validate_bind(key: &str, raw: &str) -> Result<()> {
    let Some((host, port)) = raw.rsplit_once(':') else {
        return Err(Error::Config(format!("{key} must be in host:port form")));
    };
    if host.trim().is_empty() {
        return Err(Error::Config(format!("{key} host must not be empty")));
    }
    if port.parse::<u16>().is_err() {
        return Err(Error::Config(format!("{key} must contain a valid port")));
    }
    Ok(())
}

fn parse_port(raw: Option<String>) -> Result<Option<u16>> {
    match raw {
        Some(value) => value.parse::<u16>().map(Some).map_err(|error| {
            Error::Config(format!("OMNIPILOT_PORT must be a valid port: {error}"))
        }),
        None => Ok(None),
    }
}

fn parse_positive_u64(key: &str, raw: Option<String>) -> Result<Option<u64>> {
    match raw {
        Some(value) => {
            let parsed = value.parse::<u64>().map_err(|error| {
                Error::Config(format!("{key} must be an unsigned integer: {error}"))
            })?;
            if parsed == 0 {
                return Err(Error::Config(format!("{key} must be greater than zero")));
            }
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

fn validate_explicit_credentials(config: &AppConfig) -> Result<()> {
    if let Some(secret) = &config.secret_key {
        if secret.len() < EXPLICIT_SECRET_MIN_BYTES {
            return Err(Error::Config(format!(
                "OMNIPILOT_SECRET_KEY must be at least {EXPLICIT_SECRET_MIN_BYTES} bytes"
            )));
        }
    }
    if let Some(secret) = &config.resource_secret_key {
        if secret.len() < EXPLICIT_SECRET_MIN_BYTES {
            return Err(Error::Config(format!(
                "OMNIPILOT_RESOURCE_SECRET_KEY must be at least {EXPLICIT_SECRET_MIN_BYTES} bytes"
            )));
        }
    }
    if let Some(vault_key) = &config.vault_key {
        if vault_key.len() < EXPLICIT_SECRET_MIN_BYTES {
            return Err(Error::Config(format!(
                "OMNIPILOT_VAULT_KEY must be at least {EXPLICIT_SECRET_MIN_BYTES} bytes"
            )));
        }
        if config.secret_key.as_deref() == Some(vault_key.as_str()) {
            return Err(Error::Config(
                "OMNIPILOT_VAULT_KEY must differ from OMNIPILOT_SECRET_KEY".to_owned(),
            ));
        }
        if config.resource_secret_key.as_deref() == Some(vault_key.as_str()) {
            return Err(Error::Config(
                "OMNIPILOT_VAULT_KEY must differ from OMNIPILOT_RESOURCE_SECRET_KEY".to_owned(),
            ));
        }
    }
    if let (Some(secret), Some(resource)) = (&config.secret_key, &config.resource_secret_key) {
        if secret == resource {
            return Err(Error::Config(
                "OMNIPILOT_SECRET_KEY and OMNIPILOT_RESOURCE_SECRET_KEY must differ".to_owned(),
            ));
        }
    }
    if let Some(token) = &config.api_token {
        if token.chars().count() < EXPLICIT_API_TOKEN_MIN_CHARS {
            return Err(Error::Config(format!(
                "OMNIPILOT_API_TOKEN must be at least {EXPLICIT_API_TOKEN_MIN_CHARS} characters"
            )));
        }
    }
    Ok(())
}

fn validate_resolved_credentials(config: &AppConfig) -> Result<()> {
    let secret = config.secret_key.as_deref();
    let resource = config.resource_secret_key.as_deref();
    let vault = config.vault_key.as_deref();
    for (left, right, left_name, right_name) in [
        (
            secret,
            resource,
            "OMNIPILOT_SECRET_KEY",
            "OMNIPILOT_RESOURCE_SECRET_KEY",
        ),
        (secret, vault, "OMNIPILOT_SECRET_KEY", "OMNIPILOT_VAULT_KEY"),
        (
            resource,
            vault,
            "OMNIPILOT_RESOURCE_SECRET_KEY",
            "OMNIPILOT_VAULT_KEY",
        ),
    ] {
        if let (Some(left), Some(right)) = (left, right) {
            if left == right {
                return Err(Error::Config(format!(
                    "{left_name} and {right_name} must differ"
                )));
            }
        }
    }
    Ok(())
}

fn load_or_create_secret(path: &Path) -> Result<String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => read_existing_secret(path, &metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => create_secret_file(path),
        Err(error) => Err(Error::Io(error)),
    }
}

fn read_existing_secret(path: &Path, metadata: &fs::Metadata) -> Result<String> {
    if metadata.file_type().is_symlink() {
        return Err(Error::Config(format!(
            "secret path {} must not be a symlink",
            path.display()
        )));
    }
    if !metadata.file_type().is_file() {
        return Err(Error::Config(format!(
            "secret path {} must be a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    let text = fs::read_to_string(path)?;
    validate_persisted_secret(path, &text)
}

fn validate_persisted_secret(path: &Path, text: &str) -> Result<String> {
    let secret = text.trim();
    if secret.len() < GENERATED_SECRET_MIN_LENGTH {
        return Err(Error::Config(format!(
            "persisted secret file {} is too short",
            path.display()
        )));
    }
    Ok(secret.to_owned())
}

fn create_secret_file(path: &Path) -> Result<String> {
    let secret = generate_secret()?;
    let parent = path
        .parent()
        .ok_or_else(|| Error::Config("secret path has no parent directory".to_owned()))?;
    fs::create_dir_all(parent)?;

    let mut random_suffix = [0_u8; 8];
    getrandom::fill(&mut random_suffix)
        .map_err(|error| Error::Config(format!("failed to generate temp suffix: {error}")))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secret");
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}-{}",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed),
        URL_SAFE_NO_PAD.encode(random_suffix)
    ));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let mut file = options.open(&temp_path).map_err(Error::Io)?;
    let write_result = (|| -> Result<()> {
        file.write_all(secret.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    // 同目录硬链接原子发布新密钥：不覆盖已存在文件，并发启动时失败方安全重读。
    let publish_result = fs::hard_link(&temp_path, path);
    let _ = fs::remove_file(&temp_path);
    // 目录项变更（硬链接发布 + 临时文件删除）也需要 fsync 父目录，避免崩溃后
    // 密钥文件目录项丢失或回退到旧状态。
    #[cfg(unix)]
    {
        fs::File::open(parent)?.sync_all()?;
    }
    match publish_result {
        Ok(()) => Ok(secret),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            read_existing_secret(path, &metadata)
        }
        Err(error) => Err(Error::Io(error)),
    }
}

fn generate_secret() -> Result<String> {
    let mut bytes = [0_u8; GENERATED_SECRET_BYTES];
    getrandom::fill(&mut bytes)
        .map_err(|error| Error::Config(format!("failed to generate secret: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::AppConfig;

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omnipilot-core-{}-{label}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir is created");
        dir
    }

    #[test]
    fn defaults_are_stable() {
        let config = AppConfig::default();
        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.port, 3001);
        assert_eq!(config.api_prefix, "/api/v1");
        assert_eq!(config.data_dir, std::path::Path::new("./data"));
        assert_eq!(config.db_url, None);
        assert_eq!(config.secret_key, None);
        assert_eq!(config.resource_secret_key, None);
        assert_eq!(config.vault_key, None);
        assert_eq!(config.api_token, None);
        assert_eq!(config.access_token_expire_minutes, 11_520);
        assert_eq!(config.resource_token_expire_seconds, 1_800);
        assert_eq!(config.config_cache_max_capacity, 2_048);
        assert_eq!(config.trusted_proxies, crate::TrustedProxies::empty());
        assert!(!config.emby_enabled);
        assert_eq!(config.emby_bind, "0.0.0.0:8096");
        assert!(!config.subsonic_enabled);
        assert_eq!(config.subsonic_bind, "0.0.0.0:4533");
        assert!(!config.abs_enabled);
        assert_eq!(config.abs_bind, "0.0.0.0:13378");
        assert_eq!(config.database_url(), "sqlite://./data/omnipilot.db");
    }

    #[test]
    fn lookup_overrides_all_env_values() {
        let values = HashMap::from([
            ("OMNIPILOT_HOST", "127.0.0.1"),
            ("OMNIPILOT_PORT", "0"),
            ("OMNIPILOT_DATA_DIR", "/tmp/omnipilot-data"),
            ("OMNIPILOT_API_PREFIX", "/api/v2/"),
            ("OMNIPILOT_DB_URL", "sqlite://custom.db"),
            (
                "OMNIPILOT_SECRET_KEY",
                "explicit-secret-key-0123456789abcdef",
            ),
            (
                "OMNIPILOT_RESOURCE_SECRET_KEY",
                "explicit-resource-key-0123456789abcdef",
            ),
            (
                "OMNIPILOT_VAULT_KEY",
                "vault-key-for-tests-0123456789abcdef",
            ),
            ("OMNIPILOT_API_TOKEN", "explicit-api-token-1234"),
            ("OMNIPILOT_ACCESS_TOKEN_EXPIRE_MINUTES", "60"),
            ("OMNIPILOT_RESOURCE_TOKEN_EXPIRE_SECONDS", "90"),
            ("OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY", "16"),
            ("OMNIPILOT_EMBY_ENABLED", "true"),
            ("OMNIPILOT_EMBY_BIND", "127.0.0.1:18096"),
            ("OMNIPILOT_SUBSONIC_ENABLED", "true"),
            ("OMNIPILOT_SUBSONIC_BIND", "127.0.0.1:14533"),
            ("OMNIPILOT_ABS_ENABLED", "true"),
            ("OMNIPILOT_ABS_BIND", "127.0.0.1:13379"),
        ]);
        let config = AppConfig::from_lookup(|key| values.get(key).map(|value| (*value).to_owned()))
            .expect("explicit config is valid");
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 0);
        assert_eq!(config.data_dir, PathBuf::from("/tmp/omnipilot-data"));
        assert_eq!(config.api_prefix, "/api/v2/");
        assert_eq!(
            config.normalized_api_prefix().expect("prefix normalizes"),
            "/api/v2"
        );
        assert_eq!(config.db_url.as_deref(), Some("sqlite://custom.db"));
        assert_eq!(
            config.secret_key.as_deref(),
            Some("explicit-secret-key-0123456789abcdef")
        );
        assert_eq!(
            config.resource_secret_key.as_deref(),
            Some("explicit-resource-key-0123456789abcdef")
        );
        assert_eq!(config.api_token.as_deref(), Some("explicit-api-token-1234"));
        assert_eq!(
            config.vault_key.as_deref(),
            Some("vault-key-for-tests-0123456789abcdef")
        );
        assert_eq!(config.access_token_expire_minutes, 60);
        assert_eq!(config.resource_token_expire_seconds, 90);
        assert_eq!(config.config_cache_max_capacity, 16);
        assert!(config.emby_enabled);
        assert_eq!(config.emby_bind, "127.0.0.1:18096");
        assert!(config.subsonic_enabled);
        assert_eq!(config.subsonic_bind, "127.0.0.1:14533");
        assert!(config.abs_enabled);
        assert_eq!(config.abs_bind, "127.0.0.1:13379");
        assert_eq!(config.database_url(), "sqlite://custom.db");
    }

    #[test]
    fn blank_values_fall_back_to_defaults() {
        let values = HashMap::from([
            ("OMNIPILOT_HOST", "  "),
            ("OMNIPILOT_PORT", ""),
            ("OMNIPILOT_SECRET_KEY", "   "),
        ]);
        let config = AppConfig::from_lookup(|key| values.get(key).map(|value| (*value).to_owned()))
            .expect("blank optional values use defaults");
        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.port, 3001);
        assert_eq!(config.secret_key, None);
    }

    #[test]
    fn invalid_numeric_values_are_rejected() {
        let cases = [
            ("OMNIPILOT_PORT", "70000"),
            ("OMNIPILOT_PORT", "abc"),
            ("OMNIPILOT_ACCESS_TOKEN_EXPIRE_MINUTES", "0"),
            ("OMNIPILOT_RESOURCE_TOKEN_EXPIRE_SECONDS", "0"),
            ("OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY", "0"),
            ("OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY", "many"),
            ("OMNIPILOT_EMBY_ENABLED", "maybe"),
            ("OMNIPILOT_SUBSONIC_ENABLED", "maybe"),
            ("OMNIPILOT_ABS_ENABLED", "maybe"),
        ];
        for (key, value) in cases {
            let values = HashMap::from([(key, value)]);
            let result =
                AppConfig::from_lookup(|name| values.get(name).map(|found| (*found).to_owned()));
            assert!(result.is_err(), "{key}={value} must be rejected");
        }
    }

    #[test]
    fn emby_bind_is_validated_only_when_emby_is_enabled() {
        for invalid in ["0.0.0.0", "0.0.0.0:99999", ":8096"] {
            let disabled = HashMap::from([("OMNIPILOT_EMBY_BIND", invalid)]);
            let config =
                AppConfig::from_lookup(|name| disabled.get(name).map(|found| (*found).to_owned()))
                    .unwrap_or_else(|error| panic!("disabled emby bind {invalid:?}: {error}"));
            assert!(!config.emby_enabled);
            assert_eq!(config.emby_bind, invalid);

            let enabled = HashMap::from([
                ("OMNIPILOT_EMBY_ENABLED", "true"),
                ("OMNIPILOT_EMBY_BIND", invalid),
            ]);
            let result =
                AppConfig::from_lookup(|name| enabled.get(name).map(|found| (*found).to_owned()));
            assert!(
                result.is_err(),
                "enabled emby bind {invalid:?} must be rejected"
            );
        }
        let valid = HashMap::from([
            ("OMNIPILOT_EMBY_ENABLED", "true"),
            ("OMNIPILOT_EMBY_BIND", "127.0.0.1:8096"),
        ]);
        let config =
            AppConfig::from_lookup(|name| valid.get(name).map(|found| (*found).to_owned()))
                .expect("valid enabled bind");
        assert!(config.emby_enabled);
        assert_eq!(config.emby_bind, "127.0.0.1:8096");
    }

    #[test]
    fn subsonic_and_abs_bind_are_validated_only_when_enabled() {
        for (enable_key, bind_key, valid_bind) in [
            (
                "OMNIPILOT_SUBSONIC_ENABLED",
                "OMNIPILOT_SUBSONIC_BIND",
                "127.0.0.1:4533",
            ),
            (
                "OMNIPILOT_ABS_ENABLED",
                "OMNIPILOT_ABS_BIND",
                "127.0.0.1:13378",
            ),
        ] {
            for invalid in ["0.0.0.0", "0.0.0.0:99999", ":4533"] {
                let disabled = HashMap::from([(bind_key, invalid)]);
                let config = AppConfig::from_lookup(|name| {
                    disabled.get(name).map(|found| (*found).to_owned())
                })
                .unwrap_or_else(|error| panic!("disabled {bind_key} {invalid:?}: {error}"));
                assert!(!config.subsonic_enabled && !config.abs_enabled);

                let enabled = HashMap::from([(enable_key, "true"), (bind_key, invalid)]);
                let result = AppConfig::from_lookup(|name| {
                    enabled.get(name).map(|found| (*found).to_owned())
                });
                assert!(
                    result.is_err(),
                    "enabled {bind_key} {invalid:?} must be rejected"
                );
            }
            let valid = HashMap::from([(enable_key, "true"), (bind_key, valid_bind)]);
            let config =
                AppConfig::from_lookup(|name| valid.get(name).map(|found| (*found).to_owned()))
                    .expect("valid enabled bind");
            assert!(config.subsonic_enabled || config.abs_enabled);
        }
    }

    #[test]
    fn invalid_api_prefix_is_rejected() {
        for prefix in ["/", "api/v1", "//"] {
            let values = HashMap::from([("OMNIPILOT_API_PREFIX", prefix)]);
            let result =
                AppConfig::from_lookup(|name| values.get(name).map(|found| (*found).to_owned()));
            assert!(result.is_err(), "prefix {prefix:?} must be rejected");
        }
    }

    #[test]
    fn generated_secrets_are_distinct_persistent_and_private() {
        let dir = temp_dir("secrets");
        let mut first = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        first.ensure_secrets().expect("secrets are generated");
        let secret_key = first.secret_key.clone().expect("secret key is present");
        let resource_key = first
            .resource_secret_key
            .clone()
            .expect("resource secret key is present");
        let vault_key = first.vault_key.clone().expect("vault key is present");
        assert_ne!(secret_key, resource_key);
        assert_ne!(secret_key, vault_key);
        assert_ne!(resource_key, vault_key);
        assert!(secret_key.len() >= 32);
        assert!(resource_key.len() >= 32);
        assert!(vault_key.len() >= 32);

        let mut second = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        second.ensure_secrets().expect("secrets are loaded");
        assert_eq!(second.secret_key.as_deref(), Some(secret_key.as_str()));
        assert_eq!(
            second.resource_secret_key.as_deref(),
            Some(resource_key.as_str())
        );
        assert_eq!(second.vault_key.as_deref(), Some(vault_key.as_str()));

        let mut third = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        third
            .ensure_secrets()
            .expect("new config loads same secrets");
        assert_eq!(third.secret_key, first.secret_key);
        assert_eq!(third.resource_secret_key, first.resource_secret_key);
        assert_eq!(third.vault_key, first.vault_key);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for name in [".secret_key", ".resource_secret_key", ".vault_key"] {
                let mode = fs::metadata(dir.join(name))
                    .expect("secret file exists")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{name} must be private");
            }
        }

        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }

    #[test]
    fn explicit_secrets_are_not_overwritten_or_persisted() {
        let dir = temp_dir("explicit");
        let mut config = AppConfig {
            data_dir: dir.clone(),
            secret_key: Some("explicit-secret-key-value-0123456789".to_owned()),
            resource_secret_key: Some("explicit-resource-key-value-0123456789".to_owned()),
            vault_key: Some("vault-key-explicit-0123456789abcdef".to_owned()),
            ..AppConfig::default()
        };
        config.ensure_secrets().expect("explicit secrets are kept");
        assert_eq!(
            config.secret_key.as_deref(),
            Some("explicit-secret-key-value-0123456789")
        );
        assert_eq!(
            config.resource_secret_key.as_deref(),
            Some("explicit-resource-key-value-0123456789")
        );
        assert_eq!(
            config.vault_key.as_deref(),
            Some("vault-key-explicit-0123456789abcdef")
        );
        assert!(!dir.join(".secret_key").exists());
        assert!(!dir.join(".resource_secret_key").exists());
        assert!(!dir.join(".vault_key").exists());
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }

    #[test]
    fn short_persisted_secret_is_rejected() {
        let dir = temp_dir("short");
        fs::write(dir.join(".secret_key"), "short").expect("short secret is written");
        let mut config = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        assert!(config.ensure_secrets().is_err());
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }
    #[test]
    fn weak_or_duplicate_explicit_credentials_are_rejected() {
        let cases = [
            ("OMNIPILOT_SECRET_KEY", "too-short-secret-key"),
            ("OMNIPILOT_RESOURCE_SECRET_KEY", "too-short-resource-key"),
            ("OMNIPILOT_VAULT_KEY", "too-short-vault-key"),
            ("OMNIPILOT_API_TOKEN", "short-token-123"),
        ];
        for (key, value) in cases {
            let values = HashMap::from([(key, value)]);
            let result =
                AppConfig::from_lookup(|name| values.get(name).map(|found| (*found).to_owned()));
            assert!(result.is_err(), "{key}={value} must be rejected");
        }

        let equal_secret = "same-secret-key-0123456789abcdef";
        let values = HashMap::from([
            ("OMNIPILOT_SECRET_KEY", equal_secret),
            ("OMNIPILOT_RESOURCE_SECRET_KEY", equal_secret),
        ]);
        let result =
            AppConfig::from_lookup(|name| values.get(name).map(|found| (*found).to_owned()));
        assert!(
            result.is_err(),
            "equal JWT and resource secrets must be rejected"
        );

        let shared = "shared-vault-jwt-secret-key-0123456789";
        for (jwt_env, vault_env) in [
            ("OMNIPILOT_SECRET_KEY", "OMNIPILOT_VAULT_KEY"),
            ("OMNIPILOT_RESOURCE_SECRET_KEY", "OMNIPILOT_VAULT_KEY"),
        ] {
            let values = HashMap::from([(jwt_env, shared), (vault_env, shared)]);
            let result =
                AppConfig::from_lookup(|name| values.get(name).map(|found| (*found).to_owned()));
            assert!(
                result.is_err(),
                "vault key must differ from {jwt_env} when explicitly configured"
            );
        }
    }

    #[test]
    fn trusted_proxies_are_parsed_and_invalid_values_rejected() {
        let values = HashMap::from([(
            "OMNIPILOT_TRUSTED_PROXIES",
            "127.0.0.1, 10.0.0.0/8, ::1, 2001:db8::/32",
        )]);
        let config = AppConfig::from_lookup(|key| values.get(key).map(|value| (*value).to_owned()))
            .expect("valid trusted proxies");
        assert!(
            config
                .trusted_proxies
                .is_trusted("127.0.0.1".parse().expect("ip"))
        );
        assert!(
            config
                .trusted_proxies
                .is_trusted("10.1.2.3".parse().expect("ip"))
        );
        assert!(
            config
                .trusted_proxies
                .is_trusted("::1".parse().expect("ip"))
        );
        assert!(
            !config
                .trusted_proxies
                .is_trusted("192.0.2.1".parse().expect("ip"))
        );

        for raw in ["", "   "] {
            let values = HashMap::from([("OMNIPILOT_TRUSTED_PROXIES", raw)]);
            let config =
                AppConfig::from_lookup(|key| values.get(key).map(|value| (*value).to_owned()))
                    .expect("blank trusted proxies are empty");
            assert_eq!(config.trusted_proxies, crate::TrustedProxies::empty());
        }

        for raw in [
            "127.0.0.1,",
            ",127.0.0.1",
            "127.0.0.1,,10.0.0.1",
            "localhost",
            "fe80::1%eth0",
            "10.0.0.0/33",
            "0.0.0.0/0",
            "::/0",
            "::ffff:127.0.0.0/104",
        ] {
            let values = HashMap::from([("OMNIPILOT_TRUSTED_PROXIES", raw)]);
            let result =
                AppConfig::from_lookup(|key| values.get(key).map(|value| (*value).to_owned()));
            assert!(
                result.is_err(),
                "OMNIPILOT_TRUSTED_PROXIES={raw:?} must be rejected"
            );
        }
    }

    #[test]
    fn debug_redacts_all_credentials() {
        let config = AppConfig {
            secret_key: Some("secret-key-0123456789abcdef0123456789".to_owned()),
            resource_secret_key: Some("resource-key-0123456789abcdef0123456789".to_owned()),
            vault_key: Some("vault-key-debug-0123456789abcdef".to_owned()),
            api_token: Some("api-token-0123456789".to_owned()),
            ..AppConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("secret-key-0123456789abcdef0123456789"));
        assert!(!rendered.contains("resource-key-0123456789abcdef0123456789"));
        assert!(!rendered.contains("api-token-0123456789"));
        assert!(!rendered.contains("vault-key-debug-0123456789abcdef"));
        assert_eq!(rendered.matches("[REDACTED]").count(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_secret_path_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink");
        let target = dir.join("target-secret");
        fs::write(&target, "existing-secret-0123456789abcdef0123456789")
            .expect("target secret is written");
        symlink(&target, dir.join(".secret_key")).expect("symlink is created");
        let mut config = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        let result = config.ensure_secrets();
        assert!(result.is_err(), "symlink secret path must be rejected");
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }

    #[test]
    fn vault_key_is_independent_from_jwt_and_resource_keys() {
        let dir = temp_dir("vault-independent");
        let mut first = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        first.ensure_secrets().expect("first secrets resolve");
        let vault_key = first.vault_key.clone().expect("vault key generated");
        let jwt_one = first.secret_key.clone().expect("jwt generated");

        let mut rotated = AppConfig {
            data_dir: dir.clone(),
            secret_key: Some("rotated-jwt-secret-key-0123456789abcdef".to_owned()),
            ..AppConfig::default()
        };
        rotated.ensure_secrets().expect("rotated config resolves");
        assert_ne!(rotated.secret_key.as_deref(), Some(jwt_one.as_str()));
        assert_eq!(
            rotated.vault_key.as_deref(),
            Some(vault_key.as_str()),
            "rotating JWT secret must not change the persisted vault key"
        );
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }

    #[cfg(unix)]
    #[test]
    fn existing_persisted_secret_permissions_are_tightened() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir("tighten-vault");
        let path = dir.join(".vault_key");
        fs::write(&path, "vault-key-preexisting-0123456789abcdef").expect("vault key is written");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("loose mode is set");
        let mut config = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        config.ensure_secrets().expect("secrets resolve");
        let mode = fs::metadata(&path)
            .expect("vault metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "existing secret files must be tightened to 0600"
        );
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }

    #[test]
    fn persisted_duplicate_secrets_are_rejected() {
        for (label, first, second) in [
            ("jwt-resource", ".secret_key", ".resource_secret_key"),
            ("jwt-vault", ".secret_key", ".vault_key"),
            ("resource-vault", ".resource_secret_key", ".vault_key"),
        ] {
            let dir = temp_dir(label);
            let shared = "same-persisted-secret-0123456789abcdef";
            fs::write(dir.join(first), shared).expect("first persisted secret is written");
            fs::write(dir.join(second), shared).expect("second persisted secret is written");
            let mut config = AppConfig {
                data_dir: dir.clone(),
                ..AppConfig::default()
            };
            let result = config.ensure_secrets();
            assert!(
                result.is_err(),
                "persisted duplicate secrets {first}/{second} must be rejected"
            );
            fs::remove_dir_all(&dir).expect("temp dir is removed");
        }
    }

    #[test]
    fn short_persisted_vault_key_is_rejected() {
        let dir = temp_dir("short-vault");
        fs::write(dir.join(".vault_key"), "short").expect("short vault key is written");
        let mut config = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        assert!(config.ensure_secrets().is_err());
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_vault_key_path_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink-vault");
        let target = dir.join("target-vault-key");
        fs::write(&target, "vault-key-target-0123456789abcdef")
            .expect("target vault key is written");
        symlink(&target, dir.join(".vault_key")).expect("symlink is created");
        let mut config = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        let result = config.ensure_secrets();
        assert!(result.is_err(), "symlink vault key path must be rejected");
        fs::remove_dir_all(&dir).expect("temp dir is removed");
    }
}
