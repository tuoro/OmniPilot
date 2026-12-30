//! CookieCloud 兼容的 AES-256-CBC 解密、Cookie 归组与远端拉取。
//!
//! 密文格式与 CryptoJS / OpenSSL `enc` 一致：`base64("Salted__" + salt[8] + AES-256-CBC(PKCS#7))`，
//! 密钥与 IV 由 EVP_BytesToKey（MD5，48 字节）从密码短语与盐派生。CookieCloud 的
//! 密码短语是 `md5("{uuid}-{password}")` 十六进制串的前 16 个 ASCII 字符。

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use md5::{Digest, Md5};
use serde_json::Value;

use crate::error::ClientError;
use crate::http::HttpClient;
use crate::url_safety::validate_site_url;

const SALTED_PREFIX: &[u8; 8] = b"Salted__";
const SALT_LEN: usize = 8;
const KEY_LEN: usize = 32;
const IV_LEN: usize = 16;
const BLOCK_LEN: usize = 16;
const KEY_DERIVATION_LEN: usize = KEY_LEN + IV_LEN;
const COOKIECLOUD_TIMEOUT: Duration = Duration::from_secs(30);

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

/// EVP_BytesToKey（MD5）派生 32 字节 AES 密钥与 16 字节 IV。
fn evp_bytes_to_key(passphrase: &[u8], salt: &[u8; SALT_LEN]) -> ([u8; KEY_LEN], [u8; IV_LEN]) {
    let mut material = Vec::with_capacity(passphrase.len() + SALT_LEN);
    material.extend_from_slice(passphrase);
    material.extend_from_slice(salt);
    let mut block = Md5::digest(&material);
    let mut derived = Vec::with_capacity(KEY_DERIVATION_LEN + 16);
    derived.extend_from_slice(&block);
    while derived.len() < KEY_DERIVATION_LEN {
        let mut input = Vec::with_capacity(block.len() + material.len());
        input.extend_from_slice(&block);
        input.extend_from_slice(&material);
        block = Md5::digest(&input);
        derived.extend_from_slice(&block);
    }
    let mut key = [0_u8; KEY_LEN];
    let mut iv = [0_u8; IV_LEN];
    key.copy_from_slice(&derived[..KEY_LEN]);
    iv.copy_from_slice(&derived[KEY_LEN..KEY_DERIVATION_LEN]);
    (key, iv)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

/// 由 CookieCloud 的 UUID 与密码派生解密密码短语：`md5("{uuid}-{password}")` 的
/// 小写十六进制串前 16 个 ASCII 字符。
#[must_use]
pub fn derive_cookiecloud_key(uuid: &str, password: &str) -> String {
    let digest = Md5::digest(format!("{uuid}-{password}").as_bytes());
    hex_lower(digest.as_slice()).chars().take(16).collect()
}

/// 加密为 CryptoJS/OpenSSL `Salted__` 兼容的 base64 文本（测试与兼容用途）。
///
/// `salt` 由调用方给定，便于构造固定向量；`passphrase` 是派生密钥的密码短语
/// （CookieCloud 场景下为 [`derive_cookiecloud_key`] 的结果）。
#[must_use]
pub fn encrypt_cookiecloud(plaintext: &[u8], passphrase: &[u8], salt: [u8; SALT_LEN]) -> String {
    let (key, iv) = evp_bytes_to_key(passphrase, &salt);
    let ciphertext =
        Aes256CbcEnc::new(&key.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(plaintext);
    let mut salted = Vec::with_capacity(SALTED_PREFIX.len() + SALT_LEN + ciphertext.len());
    salted.extend_from_slice(SALTED_PREFIX);
    salted.extend_from_slice(&salt);
    salted.extend_from_slice(&ciphertext);
    STANDARD.encode(salted)
}

/// 解密 `Salted__` 格式的 base64 密文并严格校验 PKCS#7 填充。
///
/// 失败（非法 base64、缺少 `Salted__` 前缀、长度非法、密码错误/填充非法）返回
/// [`ClientError::InvalidResponse`]，错误信息不回显密文或密码。
pub fn decrypt_salted(encrypted_base64: &str, passphrase: &[u8]) -> Result<Vec<u8>, ClientError> {
    let encoded = encrypted_base64.trim();
    if encoded.is_empty() {
        return Err(ClientError::InvalidResponse(
            "cookiecloud payload is empty".to_owned(),
        ));
    }
    let raw = STANDARD.decode(encoded).map_err(|_| {
        ClientError::InvalidResponse("cookiecloud payload is not valid base64".to_owned())
    })?;
    if !raw.starts_with(SALTED_PREFIX) {
        return Err(ClientError::InvalidResponse(
            "cookiecloud payload is missing the Salted__ prefix".to_owned(),
        ));
    }
    let header_len = SALTED_PREFIX.len() + SALT_LEN;
    if raw.len() < header_len + BLOCK_LEN {
        return Err(ClientError::InvalidResponse(
            "cookiecloud payload is too short".to_owned(),
        ));
    }
    let ciphertext = &raw[header_len..];
    if ciphertext.len() % BLOCK_LEN != 0 {
        return Err(ClientError::InvalidResponse(
            "cookiecloud payload has an invalid ciphertext length".to_owned(),
        ));
    }
    let mut salt = [0_u8; SALT_LEN];
    salt.copy_from_slice(&raw[SALTED_PREFIX.len()..header_len]);
    let (key, iv) = evp_bytes_to_key(passphrase, &salt);
    Aes256CbcDec::new(&key.into(), &iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| {
            ClientError::InvalidResponse(
                "cookiecloud decryption failed: wrong passphrase or invalid padding".to_owned(),
            )
        })
}

/// 用 CookieCloud 的 UUID 与密码解密 `Salted__` 密文，返回明文 JSON 字节。
pub fn decrypt_cookiecloud(
    encrypted_base64: &str,
    uuid: &str,
    password: &str,
) -> Result<Vec<u8>, ClientError> {
    let key = derive_cookiecloud_key(uuid, password);
    decrypt_salted(encrypted_base64, key.as_bytes())
}

/// CookieCloud 远端拉取配置。
#[derive(Clone)]
pub struct CookieCloudConfig {
    /// CookieCloud 服务地址（绝对 `http`/`https`，不含 query/fragment）。
    pub host: String,
    /// 用户 KEY（UUID）：参与密钥派生并出现在请求路径中，属于凭据。
    pub key: String,
    /// 端到端加密密码，属于凭据。
    pub password: String,
    /// 域名黑名单（归一化后按相等/后缀/包含匹配）。
    pub blacklist: Vec<String>,
}

impl fmt::Debug for CookieCloudConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CookieCloudConfig")
            .field("host", &self.host)
            .field("key", &omni_core::REDACTED)
            .field("password", &omni_core::REDACTED)
            .field("blacklist", &self.blacklist)
            .finish()
    }
}

/// 一次 CookieCloud 同步的结果：按归一化域名归组的 Cookie 请求头与过滤计数。
#[derive(Clone, Default)]
pub struct CookieCloudSync {
    /// 归一化域名 → `name=value; ...` Cookie 请求头。
    pub cookies: HashMap<String, String>,
    /// 因 `expirationDate`/`expires` 已过期而跳过的 Cookie 数量。
    pub skipped_expired: usize,
    /// 因命中域名黑名单而跳过的 Cookie 数量。
    pub skipped_blacklisted: usize,
    /// 因整组只有 `cf_clearance` 而被丢弃的域名组数量。
    pub skipped_cloudflare: usize,
}

impl fmt::Debug for CookieCloudSync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Cookie 值是站点登录凭据，Debug 只输出域名数量与过滤计数。
        f.debug_struct("CookieCloudSync")
            .field("domain_count", &self.cookies.len())
            .field("cookies", &omni_core::REDACTED)
            .field("skipped_expired", &self.skipped_expired)
            .field("skipped_blacklisted", &self.skipped_blacklisted)
            .field("skipped_cloudflare", &self.skipped_cloudflare)
            .finish()
    }
}

/// CookieCloud 远端拉取客户端（复用共享 [`HttpClient`] 的 4 MiB 流式上限与全局并发）。
#[derive(Clone)]
pub struct CookieCloudClient {
    http: HttpClient,
}

impl CookieCloudClient {
    /// 以共享 HTTP 客户端创建。
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// 拉取 `{host}/get/{key}`，解密并归组 Cookie。
    ///
    /// 所有错误都会用 `key` 与 `password` 做精确脱敏，错误信息不回显凭据。
    pub async fn fetch(
        &self,
        config: &CookieCloudConfig,
        now_unix: u64,
    ) -> Result<CookieCloudSync, ClientError> {
        let result = self.fetch_inner(config, now_unix).await;
        result
            .map_err(|error| error.redact_secrets(&[config.key.as_str(), config.password.as_str()]))
    }

    async fn fetch_inner(
        &self,
        config: &CookieCloudConfig,
        now_unix: u64,
    ) -> Result<CookieCloudSync, ClientError> {
        let mut url = validate_site_url(&config.host)?;
        if config.key.is_empty() {
            return Err(ClientError::Config(
                "cookiecloud key must not be empty".to_owned(),
            ));
        }
        if config.password.is_empty() {
            return Err(ClientError::Config(
                "cookiecloud password must not be empty".to_owned(),
            ));
        }
        {
            let mut segments = url.path_segments_mut().map_err(|()| {
                ClientError::Config("cookiecloud host cannot be used as a base url".to_owned())
            })?;
            segments.pop_if_empty().push("get").push(&config.key);
        }
        let body = self
            .http
            .get_bytes_global(
                "cookiecloud",
                &url,
                &[],
                COOKIECLOUD_TIMEOUT,
                &[config.key.as_str(), config.password.as_str()],
            )
            .await?;
        let payload: Value = serde_json::from_slice(&body).map_err(|error| {
            ClientError::InvalidResponse(format!("cookiecloud response is not valid json: {error}"))
        })?;
        let encrypted = payload
            .get("encrypted")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ClientError::InvalidResponse(
                    "cookiecloud response is missing the encrypted payload".to_owned(),
                )
            })?;
        let decrypted = decrypt_cookiecloud(encrypted, &config.key, &config.password)?;
        extract_cookie_map(&decrypted, &config.blacklist, now_unix)
    }
}

/// 规范化原始 Cookie 域名：小写、去 scheme/路径/端口与首尾点，**不做两段折叠**。
///
/// 用于黑名单匹配（保留子域结构）以及归组前的中间表示。
fn normalize_raw_cookie_domain(raw: &str) -> String {
    omni_storage::normalize_domain(raw)
        .trim_start_matches('.')
        .trim_end_matches('.')
        .trim()
        .to_ascii_lowercase()
}

/// 常见二级公共后缀（注册商下可注册域名的最后两段）。命中时归组键需要保留
/// 最后三段（如 `www.example.co.uk` → `example.co.uk`），不能折叠成 `co.uk`。
const SECOND_LEVEL_PUBLIC_SUFFIXES: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "com.cn", "net.cn", "org.cn", "gov.cn", "com.hk", "com.tw",
    "co.jp", "com.au", "co.kr",
];

/// 把已规范化的原始域名折叠为 CookieCloud 归组键。
///
/// 非 IP 且分段数 ≤ 3 时取最后两段（`www.example.com` → `example.com`，
/// `example.com` 保持）；>3 段或 IP 字面量原样保留。命中常见二级公共后缀时
/// 保留最后三段（`www.example.co.uk` → `example.co.uk`，`example.co.uk` 保持），
/// 避免把整个注册域折叠成 `co.uk` 之类的公共后缀。
fn fold_cookie_domain(normalized: &str) -> String {
    if normalized.is_empty() || normalized.parse::<std::net::IpAddr>().is_ok() {
        return normalized.to_owned();
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    if labels.len() >= 2 {
        let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
        if SECOND_LEVEL_PUBLIC_SUFFIXES.contains(&last_two.as_str()) {
            if labels.len() > 3 {
                return format!("{}.{}", labels[labels.len() - 3], last_two);
            }
            return normalized.to_owned();
        }
    }
    if (2..=3).contains(&labels.len()) {
        format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1])
    } else {
        normalized.to_owned()
    }
}

/// CookieCloud 归组域名：先做原始域名规范化，再做两段折叠。
fn normalize_cookie_domain(raw: &str) -> String {
    fold_cookie_domain(&normalize_raw_cookie_domain(raw))
}

/// 原始域名是否命中黑名单：精确相等或 `.entry` 子域后缀匹配（禁止 contains 子串）。
fn is_blacklisted(domain: &str, blacklist: &[String]) -> bool {
    blacklist
        .iter()
        .any(|entry| domain == entry || domain.ends_with(&format!(".{entry}")))
}

/// 大于该值的时间戳视为毫秒（1e12 秒约为公元 33658 年，正常秒级时间戳不会超过）。
const MILLISECOND_EXPIRY_THRESHOLD: f64 = 1_000_000_000_000.0;

/// 读取 Cookie 过期时间并统一为秒：`expirationDate` 优先于 `expires`；毫秒时间戳
/// （> 1e12）折算为秒，兼容秒/毫秒两种生产者。
fn cookie_expiry(cookie: &serde_json::Map<String, Value>) -> Option<f64> {
    let raw = ["expirationDate", "expires"]
        .into_iter()
        .find_map(|key| match cookie.get(key) {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
            _ => None,
        })?;
    Some(if raw > MILLISECOND_EXPIRY_THRESHOLD {
        raw / 1000.0
    } else {
        raw
    })
}

/// 从解密后的 CookieCloud JSON 提取按域名归组的 Cookie。
///
/// 接受 `{"cookie_data": {domain: [cookie, ...]}}` 或根对象本身就是该映射。
/// 规则：
/// - 域名先按 [`omni_storage::normalize_domain`] 规范化（小写、去 scheme/路径/端口与首尾点），
///   归组时非 IP 且分段 ≤3 取最后两段（`www.example.com` → `example.com`，
///   `example.com` 保持），>3 段或 IP 字面量原样保留；
/// - `expirationDate`（优先）或 `expires` ≤ `now_unix` 的 Cookie 跳过；毫秒时间戳
///   （> 1e12）先折算为秒；
/// - 原始域名（不折叠）与黑名单条目精确相等或 `.entry` 子域后缀匹配时只计入
///   `skipped_blacklisted`，**不会**从 `cookies` 中移除（已有站点仍需刷新 Cookie）；
/// - 名称以 `CookieAutoDelete` 开头的浏览器扩展 Cookie 忽略；
/// - 整组只有 `cf_clearance` 的域名组丢弃（计入 `skipped_cloudflare`）；
/// - 其余按 `name=value` 以 `"; "` 连接成 Cookie 请求头。
pub fn extract_cookie_map(
    decrypted_json: &[u8],
    blacklist: &[String],
    now_unix: u64,
) -> Result<CookieCloudSync, ClientError> {
    let root: Value = serde_json::from_slice(decrypted_json).map_err(|error| {
        ClientError::InvalidResponse(format!(
            "cookiecloud decrypted payload is not valid json: {error}"
        ))
    })?;
    let root = root.as_object().ok_or_else(|| {
        ClientError::InvalidResponse(
            "cookiecloud decrypted payload must be a json object".to_owned(),
        )
    })?;
    let contents = match root.get("cookie_data") {
        Some(Value::Object(map)) => map,
        _ => root,
    };
    let blacklist: Vec<String> = blacklist
        .iter()
        .map(|entry| normalize_raw_cookie_domain(entry))
        .filter(|entry| !entry.is_empty())
        .collect();
    let now = now_unix as f64;
    let mut sync = CookieCloudSync::default();
    let mut groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (site_key, cookies) in contents {
        let Some(cookies) = cookies.as_array() else {
            continue;
        };
        for cookie in cookies {
            let Some(cookie) = cookie.as_object() else {
                continue;
            };
            let Some(name) = cookie
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            if name.starts_with("CookieAutoDelete") {
                continue;
            }
            let raw_domain = cookie
                .get("domain")
                .and_then(Value::as_str)
                .filter(|domain| !domain.is_empty())
                .unwrap_or(site_key.as_str());
            let raw_domain = normalize_raw_cookie_domain(raw_domain);
            if raw_domain.is_empty() {
                continue;
            }
            // 黑名单只计数（供未来自动新增站点时限制），已同步的 Cookie 仍然保留。
            if is_blacklisted(&raw_domain, &blacklist) {
                sync.skipped_blacklisted += 1;
            }
            if cookie_expiry(cookie).is_some_and(|expiry| expiry <= now) {
                sync.skipped_expired += 1;
                continue;
            }
            let value = cookie.get("value").and_then(Value::as_str).unwrap_or("");
            let domain = normalize_cookie_domain(&raw_domain);
            if !groups.contains_key(&domain) {
                order.push(domain.clone());
            }
            groups
                .entry(domain)
                .or_default()
                .push((name.to_owned(), value.to_owned()));
        }
    }
    for domain in order {
        let Some(cookies) = groups.remove(&domain) else {
            continue;
        };
        if cookies.is_empty() {
            continue;
        }
        if cookies.iter().all(|(name, _)| name == "cf_clearance") {
            sync.skipped_cloudflare += 1;
            continue;
        }
        let joined = cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        sync.cookies.insert(domain, joined);
    }
    Ok(sync)
}

#[cfg(test)]
mod tests {
    use super::{fold_cookie_domain, is_blacklisted, normalize_cookie_domain};

    #[test]
    fn cookie_domains_are_lowercased_stripped_and_folded_to_two_labels() {
        assert_eq!(normalize_cookie_domain(".Example.COM."), "example.com");
        assert_eq!(
            normalize_cookie_domain(" https://WWW.Example.com/x "),
            "example.com"
        );
        assert_eq!(normalize_cookie_domain("www.example.com"), "example.com");
        assert_eq!(normalize_cookie_domain("example.com"), "example.com");
        // >3 段保留原样。
        assert_eq!(
            normalize_cookie_domain("a.b.example.com"),
            "a.b.example.com"
        );
        // IP 字面量与单段主机原样保留。
        assert_eq!(normalize_cookie_domain("127.0.0.1"), "127.0.0.1");
        assert_eq!(normalize_cookie_domain("192.168.1.10"), "192.168.1.10");
        assert_eq!(normalize_cookie_domain("[::1]"), "::1");
        assert_eq!(fold_cookie_domain("::1"), "::1");
        assert_eq!(normalize_cookie_domain("localhost"), "localhost");
        assert_eq!(normalize_cookie_domain(""), "");
    }

    #[test]
    fn blacklist_matches_exact_or_subdomain_suffix_only() {
        let blacklist = vec!["ads.example.com".to_owned()];
        assert!(is_blacklisted("ads.example.com", &blacklist));
        assert!(is_blacklisted("sub.ads.example.com", &blacklist));
        assert!(is_blacklisted("a.b.ads.example.com", &blacklist));
        assert!(!is_blacklisted("notads.example.com", &blacklist));
        assert!(!is_blacklisted("example.com", &blacklist));
        assert!(!is_blacklisted("ads.example.com.evil.net", &blacklist));
    }
}
