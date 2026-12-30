//! 通用中立 `.strm` 校验：只做本地文本校验，绝不发起任何网络请求。
//!
//! 允许的远端目标完全由调用方提供的白名单决定；错误文本不回显 URL 或主机。

use std::fs::OpenOptions;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use thiserror::Error;
use url::Url;

/// `.strm` 最大字节数（4 KiB）。
pub const MAX_STRM_BYTES: u64 = 4 * 1024;

/// 可从 URL 路径推断的媒体容器扩展名白名单。
const CONTAINER_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "mov", "webm", "ts", "avi", "m4b", "mp3", "flac", "aac", "opus", "ogg",
    "wav",
];

/// `.strm` 校验错误（错误文本绝不包含原始 URL）。
#[derive(Debug, Error)]
pub enum StrmError {
    /// I/O 错误。
    #[error("strm i/o error")]
    Io(#[from] std::io::Error),
    /// 不是常规文件。
    #[error("strm must be a regular file")]
    NotRegular,
    /// 超过大小上限。
    #[error("strm exceeds size limit")]
    TooLarge,
    /// 非法 UTF-8。
    #[error("strm is not valid utf-8")]
    InvalidUtf8,
    /// 非法内容。
    #[error("invalid strm content")]
    InvalidContent,
    /// 主机不在白名单。
    #[error("strm host is not allowed")]
    HostNotAllowed,
    /// 白名单条目格式不合法。
    #[error("invalid strm allowed host")]
    InvalidAllowedHost,
}

/// 解析后的 `.strm` 白名单条目：强类型 `(归一化主机, 可选端口)` 或显式通配符 `"*"`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrmAllowedHost {
    host: Option<String>,
    port: Option<u16>,
}

impl StrmAllowedHost {
    /// 解析单个白名单条目。
    ///
    /// 支持 `*`、域名、域名+端口、IPv4、IPv4+端口、裸 IPv6（`::1`）、方括号 IPv6
    /// （`[::1]`、`[::1]:8080`）。主机统一小写；IPv4/IPv6 规范化为标准 `IpAddr`
    /// 文本；未指定端口时仅按主机匹配，指定端口时必须匹配
    /// `Url::port_or_known_default()`。
    pub fn parse(raw: &str) -> Result<Self, StrmError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 253 {
            return Err(StrmError::InvalidAllowedHost);
        }
        if trimmed == "*" {
            return Ok(Self {
                host: None,
                port: None,
            });
        }
        if trimmed.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '/' | '@' | '\\' | '?' | '#')
        }) {
            return Err(StrmError::InvalidAllowedHost);
        }
        let (host, port) = if let Some(rest) = trimmed.strip_prefix('[') {
            let Some((inside, after)) = rest.split_once(']') else {
                return Err(StrmError::InvalidAllowedHost);
            };
            let address = inside
                .parse::<Ipv6Addr>()
                .map_err(|_| StrmError::InvalidAllowedHost)?;
            let port = if after.is_empty() {
                None
            } else {
                let port_raw = after
                    .strip_prefix(':')
                    .ok_or(StrmError::InvalidAllowedHost)?;
                Some(parse_allowed_port(port_raw)?)
            };
            (IpAddr::V6(address).to_string(), port)
        } else if let Ok(address) = trimmed.parse::<Ipv6Addr>() {
            (IpAddr::V6(address).to_string(), None)
        } else if let Ok(address) = trimmed.parse::<Ipv4Addr>() {
            (IpAddr::V4(address).to_string(), None)
        } else if let Some((host_part, port_raw)) = trimmed.rsplit_once(':') {
            if host_part.is_empty() || host_part.contains(':') {
                return Err(StrmError::InvalidAllowedHost);
            }
            (
                normalize_allowed_host(host_part)?,
                Some(parse_allowed_port(port_raw)?),
            )
        } else {
            (normalize_allowed_host(trimmed)?, None)
        };
        Ok(Self {
            host: Some(host),
            port,
        })
    }

    /// 返回归一化后的白名单条目字符串（用于持久化与去重）。
    #[must_use]
    pub fn normalized(&self) -> String {
        let Some(host) = &self.host else {
            return "*".to_owned();
        };
        let is_ipv6 = host.parse::<Ipv6Addr>().is_ok();
        match (is_ipv6, self.port) {
            (true, Some(port)) => format!("[{host}]:{port}"),
            (true, None) => format!("[{host}]"),
            (false, Some(port)) => format!("{host}:{port}"),
            (false, None) => host.clone(),
        }
    }

    /// 判断归一化 URL 主机与有效端口是否命中本条目。
    #[must_use]
    pub fn matches(&self, host: &str, port: Option<u16>) -> bool {
        let Some(allowed_host) = &self.host else {
            return true;
        };
        if allowed_host != host {
            return false;
        }
        match self.port {
            Some(expected) => port == Some(expected),
            None => true,
        }
    }
}

fn parse_allowed_port(raw: &str) -> Result<u16, StrmError> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(StrmError::InvalidAllowedHost);
    }
    raw.parse::<u16>()
        .map_err(|_| StrmError::InvalidAllowedHost)
}

fn normalize_allowed_host(raw: &str) -> Result<String, StrmError> {
    let lower = raw.to_ascii_lowercase();
    if let Ok(address) = lower.parse::<Ipv4Addr>() {
        return Ok(IpAddr::V4(address).to_string());
    }
    if let Ok(address) = lower.parse::<Ipv6Addr>() {
        return Ok(IpAddr::V6(address).to_string());
    }
    if lower.is_empty()
        || lower.len() > 253
        || !lower
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
    {
        return Err(StrmError::InvalidAllowedHost);
    }
    Ok(lower)
}

/// 解析并归一化一组白名单条目（去重并保持顺序）。
///
/// 与 [`validate_strm_text`] 共用 [`StrmAllowedHost::parse`]，供管理 API 与校验层
/// 使用同一套口径。
pub fn normalize_strm_allowed_hosts(hosts: &[String]) -> Result<Vec<String>, StrmError> {
    let mut seen = std::collections::HashSet::with_capacity(hosts.len());
    let mut normalized: Vec<String> = Vec::new();
    for raw in hosts {
        let value = StrmAllowedHost::parse(raw)?.normalized();
        if seen.insert(value.clone()) {
            normalized.push(value);
        }
    }
    Ok(normalized)
}

/// 校验通过的 `.strm` 目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrmTarget {
    /// 目标 URL。
    pub url: String,
    /// 小写主机名。
    pub host: String,
    /// 从 URL 路径推断的容器扩展名。
    pub container: Option<String>,
}

/// 校验 `.strm` 文本内容。
///
/// 允许且仅允许一个结尾 `\n` 或 `\r\n`；其余控制字符、换行、首尾空白与非
/// `http`/`https` URL 都会被拒绝。authority 段不得包含反斜杠，且严格拒绝任何
/// userinfo（`username` 或 `password` 非空），防止 302 泄露凭据。
///
/// `allowed_hosts` 为空时 fail-closed 拒绝全部目标；只有显式包含 `"*"` 才放行任意
/// `http`/`https` 主机。返回的 [`StrmTarget::url`] 是 `Url::parse` 归一化后的
/// `parsed.as_str()`，绝不回传未归一化的原始字符串。
pub fn validate_strm_text(raw: &str, allowed_hosts: &[String]) -> Result<StrmTarget, StrmError> {
    let content = strip_single_trailing_newline(raw);
    if content.is_empty()
        || content.contains('\n')
        || content.contains('\r')
        || content.chars().any(char::is_control)
        || content.chars().any(char::is_whitespace)
        || content.trim() != content
    {
        return Err(StrmError::InvalidContent);
    }
    if raw_authority_contains_backslash(content) {
        return Err(StrmError::InvalidContent);
    }
    let parsed = Url::parse(content).map_err(|_| StrmError::InvalidContent)?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(StrmError::InvalidContent);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(StrmError::InvalidContent);
    }
    let Some(url_host) = parsed.host() else {
        return Err(StrmError::InvalidContent);
    };
    let host = match url_host {
        url::Host::Domain(domain) => domain.to_ascii_lowercase(),
        url::Host::Ipv4(address) => IpAddr::V4(address).to_string(),
        url::Host::Ipv6(address) => IpAddr::V6(address).to_string(),
    };
    if host.is_empty() {
        return Err(StrmError::InvalidContent);
    }
    let port = parsed.port_or_known_default();
    let mut allowed = false;
    for raw_allowed in allowed_hosts {
        let Ok(rule) = StrmAllowedHost::parse(raw_allowed) else {
            continue;
        };
        if rule.matches(&host, port) {
            allowed = true;
            break;
        }
    }
    if !allowed {
        return Err(StrmError::HostNotAllowed);
    }
    let container = container_from_url_path(parsed.path());
    Ok(StrmTarget {
        url: parsed.as_str().to_owned(),
        host,
        container,
    })
}

/// 在 `Url::parse` 之前检查原始字符串的 authority 段不含反斜杠。
///
/// `url` crate 对特殊 scheme 会把 `\` 当路径分隔符，`https://allowed.com\@evil.com/x`
/// 可能被解析为允许主机；必须在解析前直接拒绝。
fn raw_authority_contains_backslash(content: &str) -> bool {
    let Some(scheme_end) = content.find("://") else {
        return false;
    };
    let rest = &content[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..authority_end].contains('\\')
}

/// 以 `O_NOFOLLOW` 有界读取并校验根目录内的 `.strm` 文件。
///
/// 通过 fd-relative `openat(O_NOFOLLOW)` 打开根目录内普通文件（根目录自身为 symlink
/// 也会被拒绝），并复用同一句柄读取，无 TOCTOU。
pub fn read_strm_file_contained(
    root: &Path,
    path: &Path,
    allowed_hosts: &[String],
) -> Result<StrmTarget, StrmError> {
    let file = crate::stream::open_contained_handle(root, path).map_err(|error| match error {
        // 保留真实 I/O/权限错误，便于调用方区分瞬时文件系统故障与非法内容/containment。
        crate::EmbyError::Io(error) => StrmError::Io(error),
        _ => StrmError::NotRegular,
    })?;
    read_strm_from_file(file, allowed_hosts)
}

/// 以 `O_NOFOLLOW` 有界读取并校验 `.strm` 文件。
pub fn read_strm_file(path: &Path, allowed_hosts: &[String]) -> Result<StrmTarget, StrmError> {
    let file = open_strm_file(path)?;
    read_strm_from_file(file, allowed_hosts)
}

fn read_strm_from_file(
    file: std::fs::File,
    allowed_hosts: &[String],
) -> Result<StrmTarget, StrmError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(StrmError::NotRegular);
    }
    if metadata.len() > MAX_STRM_BYTES {
        return Err(StrmError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_STRM_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_STRM_BYTES {
        return Err(StrmError::TooLarge);
    }
    let text = String::from_utf8(bytes).map_err(|_| StrmError::InvalidUtf8)?;
    validate_strm_text(&text, allowed_hosts)
}

#[cfg(unix)]
fn open_strm_file(path: &Path) -> Result<std::fs::File, StrmError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    match options.open(path) {
        Ok(file) => Ok(file),
        // O_NOFOLLOW 命中符号链接时内核返回 ELOOP：按“不是常规文件”处理。
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Err(StrmError::NotRegular),
        Err(error) => Err(StrmError::Io(error)),
    }
}

#[cfg(windows)]
fn open_strm_file(path: &Path) -> Result<std::fs::File, StrmError> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let link_metadata = std::fs::symlink_metadata(path)?;
    if link_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !link_metadata.is_file()
    {
        return Err(StrmError::NotRegular);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err(StrmError::NotRegular);
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_strm_file(path: &Path) -> Result<std::fs::File, StrmError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(StrmError::NotRegular);
    }
    let file = OpenOptions::new().read(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(StrmError::NotRegular);
    }
    Ok(file)
}

/// 去掉唯一一个结尾换行（`\n` 或 `\r\n`），其余换行保留给后续校验拒绝。
fn strip_single_trailing_newline(raw: &str) -> &str {
    if let Some(stripped) = raw.strip_suffix("\r\n") {
        stripped
    } else if let Some(stripped) = raw.strip_suffix('\n') {
        stripped
    } else {
        raw
    }
}

/// 从 URL 路径最后一段的扩展名推断容器；未知扩展名返回 `None`。
fn container_from_url_path(path: &str) -> Option<String> {
    let last_segment = path.rsplit('/').next()?;
    let (_, extension) = last_segment.rsplit_once('.')?;
    if extension.is_empty() {
        return None;
    }
    let extension = extension.to_ascii_lowercase();
    CONTAINER_EXTENSIONS
        .contains(&extension.as_str())
        .then_some(extension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omni-emby-strm-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir is created");
        dir
    }

    fn allowed(hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|host| (*host).to_owned()).collect()
    }

    #[test]
    fn accepts_http_and_https_urls_with_normalized_output() {
        let any = allowed(&["*"]);
        let http = validate_strm_text("http://example.com/movie.mkv", &any).expect("http url");
        assert_eq!(http.url, "http://example.com/movie.mkv");
        assert_eq!(http.host, "example.com");
        assert_eq!(http.container.as_deref(), Some("mkv"));

        let https = validate_strm_text("HTTPS://Example.COM/Show/Episode.MP4?token=abc#t=1", &any)
            .expect("https url");
        assert_eq!(
            https.url,
            "https://example.com/Show/Episode.MP4?token=abc#t=1"
        );
        assert_eq!(https.host, "example.com");
        assert_eq!(https.container.as_deref(), Some("mp4"));

        let default_port =
            validate_strm_text("https://Example.com:443/a.mkv", &any).expect("default port");
        assert_eq!(default_port.url, "https://example.com/a.mkv");
    }

    #[test]
    fn accepts_exactly_one_trailing_newline() {
        let any = allowed(&["*"]);
        assert!(validate_strm_text("https://example.com/a.mkv\n", &any).is_ok());
        assert!(validate_strm_text("https://example.com/a.mkv\r\n", &any).is_ok());
        assert!(validate_strm_text("https://example.com/a.mkv\n\n", &any).is_err());
        assert!(validate_strm_text("https://example.com/a.mkv\r\n\r\n", &any).is_err());
        assert!(validate_strm_text("https://example.com/a.mkv\r", &any).is_err());
        assert!(validate_strm_text(" https://example.com/a.mkv\n", &any).is_err());
        assert!(validate_strm_text("https://example.com/a.mkv \n", &any).is_err());

        let target = validate_strm_text("https://example.com/a.mkv\r\n", &any).expect("crlf");
        assert_eq!(target.url, "https://example.com/a.mkv");
        let target = validate_strm_text("https://example.com/a.mkv\n", &any).expect("lf");
        assert_eq!(target.url, "https://example.com/a.mkv");
    }

    #[test]
    fn rejects_multiline_control_characters_and_whitespace() {
        let any = allowed(&["*"]);
        assert!(validate_strm_text("https://example.com/a\nhttps://example.com/b", &any).is_err());
        assert!(
            validate_strm_text("https://example.com/a\r\nhttps://example.com/b", &any).is_err()
        );
        assert!(validate_strm_text("https://example.com/a\u{0}.mkv", &any).is_err());
        assert!(validate_strm_text("https://example.com/a\t.mkv", &any).is_err());
        assert!(validate_strm_text("https://example.com/a b.mkv", &any).is_err());
        assert!(validate_strm_text("", &any).is_err());
        assert!(validate_strm_text("\n", &any).is_err());
        assert!(validate_strm_text("   ", &any).is_err());
    }

    #[test]
    fn rejects_non_http_schemes_and_invalid_urls() {
        let any = allowed(&["*"]);
        for raw in [
            "file:///etc/passwd",
            "ftp://example.com/movie.mkv",
            "javascript:alert(1)",
            "data:text/plain,hello",
            "not a url",
            "https://",
            "http://",
            "//example.com/movie.mkv",
        ] {
            assert!(
                validate_strm_text(raw, &any).is_err(),
                "should reject {raw}"
            );
        }
    }

    #[test]
    fn whitelist_matching_is_exact_case_insensitive_and_trimmed() {
        let hosts = allowed(&["  CDN.Example.COM  ", "backup.example.org"]);
        let target =
            validate_strm_text("https://cdn.example.com/movie.mkv", &hosts).expect("allowed");
        assert_eq!(target.host, "cdn.example.com");
        let target = validate_strm_text("https://BACKUP.EXAMPLE.ORG/movie.mkv", &hosts)
            .expect("allowed case-insensitively");
        assert_eq!(target.host, "backup.example.org");

        assert!(matches!(
            validate_strm_text("https://evil.example.com/movie.mkv", &hosts),
            Err(StrmError::HostNotAllowed)
        ));
        assert!(matches!(
            validate_strm_text("https://example.com/movie.mkv", &hosts),
            Err(StrmError::HostNotAllowed)
        ));
        assert!(matches!(
            validate_strm_text("https://any.example.net/movie.mkv", &[]),
            Err(StrmError::HostNotAllowed)
        ));
        assert!(validate_strm_text("https://any.example.net/movie.mkv", &allowed(&["*"])).is_ok());
    }

    #[test]
    fn empty_whitelist_fails_closed_and_wildcard_allows_any() {
        assert!(matches!(
            validate_strm_text("https://example.com/movie.mkv", &[]),
            Err(StrmError::HostNotAllowed)
        ));
        for raw in [
            "http://example.com/movie.mkv",
            "https://example.com/movie.mkv",
            "http://[::1]:8080/movie.mkv",
        ] {
            assert!(
                validate_strm_text(raw, &allowed(&["*"])).is_ok(),
                "wildcard allows {raw}"
            );
        }
    }

    #[test]
    fn whitelist_port_matching_is_exact_or_optional() {
        let host_with_port = allowed(&["nas.local:8080"]);
        assert!(
            validate_strm_text("http://nas.local:8080/a.mkv", &host_with_port).is_ok(),
            "exact port matches"
        );
        assert!(matches!(
            validate_strm_text("http://nas.local:8081/a.mkv", &host_with_port),
            Err(StrmError::HostNotAllowed)
        ));
        assert!(matches!(
            validate_strm_text("http://nas.local/a.mkv", &host_with_port),
            Err(StrmError::HostNotAllowed)
        ));
        let host_only = allowed(&["nas.local"]);
        assert!(validate_strm_text("http://nas.local/a.mkv", &host_only).is_ok());
        assert!(validate_strm_text("http://nas.local:8080/a.mkv", &host_only).is_ok());
        let default_port = allowed(&["nas.local:443"]);
        assert!(validate_strm_text("https://nas.local/a.mkv", &default_port).is_ok());
        assert!(matches!(
            validate_strm_text("http://nas.local/a.mkv", &default_port),
            Err(StrmError::HostNotAllowed)
        ));
    }

    #[test]
    fn whitelist_supports_ipv6_forms_and_normalizes_addresses() {
        for entry in ["::1", "[::1]", "[0:0:0:0:0:0:0:1]"] {
            let hosts = allowed(&[entry]);
            let target = validate_strm_text("http://[::1]:8080/a.mkv", &hosts)
                .unwrap_or_else(|error| panic!("entry {entry}: {error}"));
            assert_eq!(target.host, "::1");
            assert_eq!(target.url, "http://[::1]:8080/a.mkv");
            let default = validate_strm_text("https://[::1]/a.mkv", &hosts).expect("default");
            assert_eq!(default.host, "::1");
        }
        let with_port = allowed(&["[::1]:8080"]);
        assert!(validate_strm_text("http://[::1]:8080/a.mkv", &with_port).is_ok());
        assert!(matches!(
            validate_strm_text("http://[::1]:8081/a.mkv", &with_port),
            Err(StrmError::HostNotAllowed)
        ));
        assert!(matches!(
            validate_strm_text("https://[::1]/a.mkv", &with_port),
            Err(StrmError::HostNotAllowed)
        ));
        let ipv4 = allowed(&["192.168.1.10:5244"]);
        assert!(validate_strm_text("http://192.168.1.10:5244/a.mkv", &ipv4).is_ok());
        assert!(matches!(
            validate_strm_text("http://192.168.1.10:5245/a.mkv", &ipv4),
            Err(StrmError::HostNotAllowed)
        ));
    }

    #[test]
    fn shared_whitelist_parser_normalizes_dedupes_and_rejects_invalid() {
        let hosts = allowed(&[
            "NAS.LOCAL",
            " nas.local ",
            "NAS.LOCAL:8080",
            "[::1]:8080",
            "::1",
            "*",
        ]);
        assert_eq!(
            normalize_strm_allowed_hosts(&hosts).expect("valid hosts"),
            vec!["nas.local", "nas.local:8080", "[::1]:8080", "[::1]", "*"]
        );
        for bad in [
            "",
            "http://nas.local",
            "nas.local/path",
            "user@nas.local",
            "bad host",
            "[::1",
            "[::1]:99999",
            "nas.local:abc",
            "nas.local:",
            "nas.local\\x",
        ] {
            assert!(
                normalize_strm_allowed_hosts(&[bad.to_owned()]).is_err(),
                "should reject whitelist entry {bad:?}"
            );
        }
    }

    #[test]
    fn extracts_container_from_path_only() {
        let any = allowed(&["*"]);
        let cases = [
            ("https://example.com/movie.mkv", Some("mkv")),
            ("https://example.com/movie.MP4?x=.mkv", Some("mp4")),
            ("https://example.com/movie", None),
            ("https://example.com/", None),
            ("https://example.com/movie.exe", None),
            ("https://example.com/dir.mkv/movie", None),
            ("https://example.com/movie.flac", Some("flac")),
            ("https://example.com/movie.opus", Some("opus")),
            ("https://example.com/movie.wav", Some("wav")),
        ];
        for (raw, expected) in cases {
            let target = validate_strm_text(raw, &any).expect("valid url");
            assert_eq!(target.container.as_deref(), expected, "container for {raw}");
        }
    }

    #[test]
    fn rejects_userinfo_and_backslash_in_authority() {
        let any = allowed(&["*"]);
        for raw in [
            "https://user:secret@cdn.example.com:8443/movie.mkv",
            "https://user@cdn.example.com/movie.mkv",
            "https://:secret@cdn.example.com/movie.mkv",
            "https://allowed.com\\@evil.com/x.mkv",
            "https://allowed.com\\evil.com/x.mkv",
            "http://allowed.com\\\\evil.com/x.mkv",
        ] {
            let result = validate_strm_text(raw, &any);
            assert!(
                matches!(result, Err(StrmError::InvalidContent)),
                "should reject {raw}: {result:?}"
            );
        }
        // 端口本身仍允许（不含 userinfo）。
        let target = validate_strm_text("https://cdn.example.com:8443/movie.mkv", &any)
            .expect("port allowed");
        assert_eq!(target.url, "https://cdn.example.com:8443/movie.mkv");
        assert_eq!(target.host, "cdn.example.com");
        assert_eq!(target.container.as_deref(), Some("mkv"));
    }

    #[test]
    fn errors_do_not_echo_url_or_host() {
        let raw = "ftp://secret.example.com/private/token-123.mkv";
        let error = validate_strm_text(raw, &allowed(&["*"])).expect_err("scheme is rejected");
        let display = error.to_string();
        assert!(!display.contains("secret.example.com"));
        assert!(!display.contains("token-123"));
        assert!(!display.contains(raw));

        let raw = "https://forbidden.example.com/private/token-456.mkv";
        let error = validate_strm_text(raw, &allowed(&["allowed.example.com"]))
            .expect_err("host is rejected");
        let display = error.to_string();
        assert!(!display.contains("forbidden.example.com"));
        assert!(!display.contains("token-456"));
        assert!(!display.contains(raw));
        assert_eq!(display, "strm host is not allowed");
    }

    #[test]
    fn reads_valid_strm_file() {
        let dir = temp_dir("read");
        let path = dir.join("movie.strm");
        std::fs::write(&path, "https://cdn.example.com/movie.mkv\r\n").expect("write strm");
        let target = read_strm_file(&path, &allowed(&["cdn.example.com"])).expect("read strm");
        assert_eq!(target.url, "https://cdn.example.com/movie.mkv");
        assert_eq!(target.host, "cdn.example.com");
        assert_eq!(target.container.as_deref(), Some("mkv"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn rejects_oversized_strm_file_and_accepts_exact_limit() {
        let dir = temp_dir("oversize");
        let path = dir.join("big.strm");
        let prefix = "https://example.com/";
        let payload = format!("{prefix}{}", "a".repeat(MAX_STRM_BYTES as usize));
        std::fs::write(&path, &payload).expect("write big strm");
        assert!(matches!(
            read_strm_file(&path, &[]),
            Err(StrmError::TooLarge)
        ));

        let exact = dir.join("exact.strm");
        let exact_payload = format!(
            "{prefix}{}",
            "a".repeat(MAX_STRM_BYTES as usize - prefix.len())
        );
        assert_eq!(exact_payload.len() as u64, MAX_STRM_BYTES);
        std::fs::write(&exact, &exact_payload).expect("write exact strm");
        assert!(read_strm_file(&exact, &allowed(&["*"])).is_ok());

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn rejects_invalid_utf8_missing_and_non_regular() {
        let dir = temp_dir("invalid");
        let bad = dir.join("bad.strm");
        std::fs::write(&bad, [0x66, 0x74, 0x70, 0xFF, 0xFE]).expect("write invalid utf-8");
        assert!(matches!(
            read_strm_file(&bad, &[]),
            Err(StrmError::InvalidUtf8)
        ));

        let missing = dir.join("missing.strm");
        assert!(matches!(
            read_strm_file(&missing, &[]),
            Err(StrmError::Io(_))
        ));

        let subdir = dir.join("folder.strm");
        std::fs::create_dir_all(&subdir).expect("create dir");
        assert!(matches!(
            read_strm_file(&subdir, &[]),
            Err(StrmError::NotRegular)
        ));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_strm_file() {
        let dir = temp_dir("symlink");
        let target = dir.join("target.strm");
        std::fs::write(&target, "https://example.com/movie.mkv").expect("write target");
        let link = dir.join("link.strm");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        assert!(matches!(
            read_strm_file(&link, &allowed(&["*"])),
            Err(StrmError::NotRegular)
        ));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn contained_reader_rejects_symlink_components_inside_root() {
        let dir = temp_dir("contained-symlink");
        let root = dir.join("root");
        let real_dir = root.join("real");
        std::fs::create_dir_all(&real_dir).expect("real dir");
        std::fs::write(real_dir.join("movie.strm"), "https://example.com/movie.mkv")
            .expect("write strm");
        std::os::unix::fs::symlink(&real_dir, root.join("alias")).expect("dir symlink");
        let hosts = allowed(&["example.com"]);
        assert!(read_strm_file_contained(&root, &real_dir.join("movie.strm"), &hosts).is_ok());
        assert!(matches!(
            read_strm_file_contained(&root, &root.join("alias").join("movie.strm"), &hosts),
            Err(StrmError::NotRegular)
        ));
        let outside = dir.join("outside.strm");
        std::fs::write(&outside, "https://example.com/movie.mkv").expect("outside");
        assert!(matches!(
            read_strm_file_contained(&root, &outside, &hosts),
            Err(StrmError::NotRegular)
        ));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
