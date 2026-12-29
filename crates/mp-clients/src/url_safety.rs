//! 站点 URL 安全校验与页面链接解析。
//!
//! 站点配置的根地址必须是绝对 `http`/`https` URL 且不带 query/fragment；从页面
//! 解析出的链接只允许同主机、且禁止 HTTPS → HTTP 降级，避免凭据被带到外站。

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

/// 把页面中的链接解析为同主机、无降级的绝对 URL。
///
/// 拒绝空串、控制字符、userinfo 与非 `http`/`https` 协议（`javascript:`、
/// `file:`、`data:` 等）；相对地址按 `base` 解析；跨主机或 HTTPS → HTTP
/// 降级返回 `None`；fragment 被移除，query 保留。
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
    let same_host = match (base.host_str(), resolved.host_str()) {
        (Some(base_host), Some(host)) => host.eq_ignore_ascii_case(base_host),
        _ => false,
    };
    if !same_host {
        return None;
    }
    if base.scheme() == "https" && resolved.scheme() == "http" {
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
}
