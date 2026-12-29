//! 站点 URL 安全校验与页面链接解析。
//!
//! 站点配置的根地址必须是绝对 `http`/`https` URL 且不带 query/fragment；从页面
//! 解析出的链接必须同源（scheme/host/port 一致，仅允许 `http:80 → https:443` 标准
//! 升级），避免凭据被带到外站或其它端口。

use url::Url;

use crate::error::ClientError;

fn contains_control_chars(raw: &str) -> bool {
    raw.chars().any(char::is_control)
}

/// 原始文本的 authority 部分是否含 `@`。
///
/// `Url` 会把 `http://@host` 这类空 userinfo 规范化掉，因此需要在原始文本上
/// 直接检查 authority。相对路径（`/@foo`）不会被误判为 userinfo。
fn authority_has_at(raw: &str) -> bool {
    let rest = if let Some((_scheme, rest)) = raw.split_once("://") {
        rest
    } else if let Some(rest) = raw.strip_prefix("//") {
        rest
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    authority.contains('@')
}

/// 是否同源，或属于唯一允许的 `http:80 → https:443` 标准升级。
///
/// - host 大小写不敏感相等；
/// - 同 scheme 时 `port_or_known_default()` 必须相等（`https://host` 与
///   `https://host:443` 视为同端口）；
/// - 唯一允许的 scheme 变化是 `http`（默认端口 80）→ `https`（默认端口 443）；
/// - 禁止 `https → http`，禁止任何其他端口变化（同 host 不同端口、`http:8080 →
///   https:8080` 等都不允许）。
#[must_use]
pub fn same_origin_or_standard_upgrade(previous: &Url, next: &Url) -> bool {
    let same_host = match (previous.host_str(), next.host_str()) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => return false,
    };
    if !same_host {
        return false;
    }
    let previous_port = previous.port_or_known_default();
    let next_port = next.port_or_known_default();
    match (previous.scheme(), next.scheme()) {
        ("http", "http") | ("https", "https") => previous_port == next_port,
        ("http", "https") => previous_port == Some(80) && next_port == Some(443),
        _ => false,
    }
}

/// 校验站点根地址：绝对 `http`/`https` URL，必须有主机名，不含 userinfo
/// （包括空的 `@`）、控制字符、query 或 fragment。
///
/// 失败时返回 [`ClientError::Config`]，错误信息不回显原始 URL。
pub fn validate_site_url(raw: &str) -> Result<Url, ClientError> {
    if contains_control_chars(raw) {
        return Err(ClientError::Config(
            "site url must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config("site url must not be empty".to_owned()));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|error| ClientError::Config(format!("invalid site url: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ClientError::Config(
            "site url scheme must be http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ClientError::Config(
            "site url must include a host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || authority_has_at(trimmed) {
        return Err(ClientError::Config(
            "site url must not contain userinfo".to_owned(),
        ));
    }
    if parsed.query().is_some() {
        return Err(ClientError::Config(
            "site url must not contain a query string".to_owned(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(ClientError::Config(
            "site url must not contain a fragment".to_owned(),
        ));
    }
    Ok(parsed)
}

/// 把页面中的链接解析为同源（或 `http:80 → https:443` 标准升级）的绝对 URL。
///
/// 拒绝空串、控制字符、userinfo 与非 `http`/`https` 协议（`javascript:`、
/// `file:`、`data:` 等）；相对地址按 `base` 解析；跨主机、跨端口、HTTPS → HTTP
/// 降级返回 `None`（判定见 [`same_origin_or_standard_upgrade`]）；fragment 被移除，
/// query 保留。
pub fn resolve_site_url(base: &Url, href: &str) -> Option<Url> {
    if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none_or(str::is_empty) {
        return None;
    }
    if contains_control_chars(href) {
        return None;
    }
    let trimmed = href.trim();
    if trimmed.is_empty() || authority_has_at(trimmed) {
        return None;
    }
    let mut resolved = match Url::parse(trimmed) {
        Ok(absolute) => absolute,
        Err(url::ParseError::RelativeUrlWithoutBase) => base.join(trimmed).ok()?,
        Err(_) => return None,
    };
    if !matches!(resolved.scheme(), "http" | "https") {
        return None;
    }
    if !same_origin_or_standard_upgrade(base, &resolved) {
        return None;
    }
    if !resolved.username().is_empty() || resolved.password().is_some() {
        return None;
    }
    resolved.set_fragment(None);
    Some(resolved)
}

#[cfg(test)]
mod tests {
    use super::{resolve_site_url, validate_site_url};
    use url::Url;

    fn base() -> Url {
        Url::parse("https://tracker.example.com/torrents.php").expect("base url parses")
    }

    #[test]
    fn validate_accepts_absolute_http_urls() {
        assert_eq!(
            validate_site_url("https://tracker.example.com")
                .expect("valid")
                .as_str(),
            "https://tracker.example.com/"
        );
        assert!(validate_site_url("http://127.0.0.1:8080/nexus").is_ok());
        assert!(validate_site_url("  https://tracker.example.com/  ").is_ok());
    }

    #[test]
    fn validate_rejects_dangerous_forms() {
        for invalid in [
            "",
            "   ",
            "tracker.example.com",
            "/relative/path",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<b>x</b>",
            "ftp://tracker.example.com/",
            "https://user:pw@tracker.example.com/",
            "https://user@tracker.example.com/",
            "http://@tracker.example.com/",
            "https://tracker.example.com/?q=1",
            "https://tracker.example.com/#frag",
            "https://tracker.example.com/?",
            "https://tracker.example.com/#",
            "https://tracker.example.com/\u{0007}",
            "https://tracker.example.com/\n",
            "http://",
        ] {
            assert!(
                validate_site_url(invalid).is_err(),
                "expected site url to be rejected: {invalid:?}"
            );
        }
    }

    #[test]
    fn resolve_rejects_unsafe_schemes_and_control_chars() {
        for href in [
            "",
            "   ",
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "file:///etc/passwd",
            "data:text/html;base64,PHNjcmlwdD4=",
            "ftp://tracker.example.com/x",
            "mailto:a@tracker.example.com",
            "details.php?id=1\n",
            "details.php\u{0000}",
        ] {
            assert!(
                resolve_site_url(&base(), href).is_none(),
                "expected href to be rejected: {href:?}"
            );
        }
    }

    #[test]
    fn resolve_rejects_userinfo_including_empty_at() {
        for href in [
            "https://user:pw@tracker.example.com/x",
            "https://user@tracker.example.com/x",
            "https://@tracker.example.com/x",
            "//user@tracker.example.com/x",
        ] {
            assert!(
                resolve_site_url(&base(), href).is_none(),
                "expected href to be rejected: {href:?}"
            );
        }
    }

    #[test]
    fn resolve_rejects_cross_host_and_protocol_relative_evil() {
        for href in [
            "https://evil.example.net/x",
            "http://evil.example.net/x",
            "//evil.example.net/x",
            "//evil.example.net",
            "https://tracker.example.com.evil.net/x",
        ] {
            assert!(
                resolve_site_url(&base(), href).is_none(),
                "expected href to be rejected: {href:?}"
            );
        }
    }

    #[test]
    fn resolve_accepts_same_host_relative_links() {
        let resolved = resolve_site_url(&base(), "/details.php?id=42").expect("relative path");
        assert_eq!(
            resolved.as_str(),
            "https://tracker.example.com/details.php?id=42"
        );

        let sibling = resolve_site_url(&base(), "details.php?id=7").expect("sibling path");
        assert_eq!(
            sibling.as_str(),
            "https://tracker.example.com/details.php?id=7"
        );

        let absolute = resolve_site_url(&base(), "HTTPS://TRACKER.EXAMPLE.COM/x#part")
            .expect("same host absolute");
        assert_eq!(absolute.as_str(), "https://tracker.example.com/x");
        assert!(absolute.fragment().is_none());

        let fragment = resolve_site_url(&base(), "/x#only-fragment").expect("fragment stripped");
        assert_eq!(fragment.as_str(), "https://tracker.example.com/x");

        let protocol_relative_same_host = resolve_site_url(&base(), "//tracker.example.com/y")
            .expect("same host protocol relative");
        assert_eq!(
            protocol_relative_same_host.as_str(),
            "https://tracker.example.com/y"
        );
    }

    #[test]
    fn resolve_blocks_https_downgrade_but_allows_upgrade() {
        assert!(resolve_site_url(&base(), "http://tracker.example.com/x").is_none());
        let http_base = Url::parse("http://tracker.example.com/").expect("http base");
        let upgraded = resolve_site_url(&http_base, "https://tracker.example.com/x")
            .expect("http to https upgrade allowed");
        assert_eq!(upgraded.as_str(), "https://tracker.example.com/x");
        assert!(resolve_site_url(&http_base, "/plain").is_some());
    }

    #[test]
    fn resolve_rejects_any_port_change() {
        // 同 host 不同端口：默认 443 → 显式 8443，显式 8443 → 默认 443。
        assert!(resolve_site_url(&base(), "https://tracker.example.com:8443/x").is_none());
        let explicit = Url::parse("https://tracker.example.com:8443/torrents.php")
            .expect("explicit port base");
        assert!(resolve_site_url(&explicit, "https://tracker.example.com/x").is_none());
        // 非标准 http 端口不能升级到 https。
        let http_8080 = Url::parse("http://tracker.example.com:8080/").expect("http base");
        assert!(resolve_site_url(&http_8080, "https://tracker.example.com/x").is_none());
        assert!(resolve_site_url(&http_8080, "https://tracker.example.com:8080/x").is_none());
        // 同端口的相对链接仍然允许。
        let same_port = resolve_site_url(&http_8080, "/details.php").expect("same origin");
        assert_eq!(
            same_port.as_str(),
            "http://tracker.example.com:8080/details.php"
        );
        // 显式 :443 与默认端口等价。
        assert!(resolve_site_url(&base(), "https://tracker.example.com:443/x").is_some());
        assert!(resolve_site_url(&base(), "http://tracker.example.com:80/x").is_none());
    }

    #[test]
    fn same_origin_or_standard_upgrade_enforces_scheme_host_and_port() {
        use super::same_origin_or_standard_upgrade as allowed;
        let url = |raw: &str| Url::parse(raw).expect("test url parses");

        // 同源（host 大小写不敏感，默认端口与显式端口等价）。
        assert!(allowed(
            &url("https://api.example.com/a"),
            &url("https://api.example.com/b")
        ));
        assert!(allowed(
            &url("https://api.example.com/a"),
            &url("https://API.EXAMPLE.COM:443/b")
        ));
        assert!(allowed(
            &url("http://api.example.com:80/a"),
            &url("http://api.example.com/b")
        ));
        assert!(allowed(
            &url("http://127.0.0.1:8080/a"),
            &url("http://127.0.0.1:8080/b")
        ));

        // 唯一允许的升级：http:80 → https:443。
        assert!(allowed(
            &url("http://api.example.com/a"),
            &url("https://api.example.com/b")
        ));
        assert!(allowed(
            &url("http://api.example.com:80/a"),
            &url("https://api.example.com:443/b")
        ));

        // 禁止 https → http。
        assert!(!allowed(
            &url("https://api.example.com/a"),
            &url("http://api.example.com/b")
        ));
        // 禁止任何其他端口变化。
        assert!(!allowed(
            &url("https://api.example.com/a"),
            &url("https://api.example.com:8443/b")
        ));
        assert!(!allowed(
            &url("https://api.example.com:8443/a"),
            &url("https://api.example.com/b")
        ));
        assert!(!allowed(
            &url("http://api.example.com:8080/a"),
            &url("https://api.example.com/b")
        ));
        assert!(!allowed(
            &url("http://api.example.com:8080/a"),
            &url("https://api.example.com:8080/b")
        ));
        assert!(!allowed(
            &url("http://api.example.com/a"),
            &url("https://api.example.com:8443/b")
        ));
        // 跨 host。
        assert!(!allowed(
            &url("https://api.example.com/a"),
            &url("https://evil.example.com/b")
        ));
        // 非 http(s) scheme 一律拒绝。
        assert!(!allowed(
            &url("ftp://api.example.com/a"),
            &url("ftp://api.example.com/b")
        ));
    }
}
