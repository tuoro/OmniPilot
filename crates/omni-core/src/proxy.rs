//! 可信反向代理配置与客户端来源 IP 解析。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use ipnet::IpNet;

use crate::error::{Error, Result};

/// 可信反向代理环境变量名：逗号分隔的 IP 或 CIDR。
pub const TRUSTED_PROXIES_ENV: &str = "OMNIPILOT_TRUSTED_PROXIES";
/// 单次 `X-Forwarded-For` 解析最多处理的跳数（防止超长链 CPU 放大）。
const MAX_FORWARDED_HOPS: usize = 64;

/// 可信反向代理地址集合。
///
/// 默认为空集合（fail-closed）：不信任任何代理，忽略 `X-Forwarded-For` 与
/// `X-Forwarded-Proto`。配置只接受裸 IP 或 CIDR，拒绝 hostname、zone id、空条目、
/// 全网放行 `0.0.0.0/0` / `::/0` 以及 IPv4-mapped IPv6 CIDR。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    nets: Vec<IpNet>,
}

impl TrustedProxies {
    /// 创建空集合（不信任任何代理）。
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// 从 `OMNIPILOT_TRUSTED_PROXIES` 环境变量加载；未设置或全空白视为空集合。
    pub fn from_env() -> Result<Self> {
        match std::env::var(TRUSTED_PROXIES_ENV) {
            Ok(raw) => Self::parse(&raw),
            Err(std::env::VarError::NotPresent) => Ok(Self::empty()),
            Err(std::env::VarError::NotUnicode(_)) => Err(Error::Config(format!(
                "{TRUSTED_PROXIES_ENV} must be valid UTF-8"
            ))),
        }
    }

    /// 解析逗号分隔的可信代理列表（IP 或 CIDR）。
    ///
    /// 未设置或全空白返回空集合；空条目（含首尾逗号、连续逗号）与任何非法条目
    /// 均返回 [`Error::Config`]，在启动阶段 fail-closed 拒绝。
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.trim().is_empty() {
            return Ok(Self::empty());
        }
        let mut nets = Vec::new();
        for token in raw.split(',') {
            let token = token.trim();
            if token.is_empty() {
                return Err(Error::Config(format!(
                    "{TRUSTED_PROXIES_ENV} must not contain empty entries"
                )));
            }
            nets.push(parse_proxy_entry(token)?);
        }
        Ok(Self { nets })
    }

    /// 判断给定 IP 是否命中可信代理集合（先做 IPv4-mapped IPv6 归一化）。
    #[must_use]
    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.nets.iter().any(|net| net.contains(&ip))
    }

    /// 从直连 `peer` 与全部 `X-Forwarded-For` 头解析真实客户端 IP。
    ///
    /// `peer` 不可信时直接返回归一化后的 `peer` 并完全忽略 XFF。可信时逆序遍历
    /// 所有 XFF 头及逗号分隔的 token，遇到第一个不可信 IP 即返回；遇到畸形 token
    /// 立即停止并返回当前最后一个合法可信跳（或原始 peer）。最多处理 64 跳。
    #[must_use]
    pub fn resolve_client_ip(&self, peer: IpAddr, xff_headers: &[&str]) -> IpAddr {
        let byte_headers: Vec<&[u8]> = xff_headers.iter().map(|header| header.as_bytes()).collect();
        self.resolve_client_ip_bytes(peer, &byte_headers)
    }

    /// 与 [`Self::resolve_client_ip`] 相同，但直接接收原始头字节，避免左侧伪造的
    /// 非 UTF-8 `X-Forwarded-For` 污染右侧可信代理追加的合法跳。
    ///
    /// 逆序剥离时只有真正走到某个非 UTF-8 头才停止并回退 `current`；右侧已解析
    /// 出的不可信客户端 IP 会立即返回，不再查看左侧脏头。
    #[must_use]
    pub fn resolve_client_ip_bytes(&self, peer: IpAddr, xff_headers: &[&[u8]]) -> IpAddr {
        self.walk_trusted_chain(peer, xff_headers).0
    }

    /// 播放会话来源解析的严格版本（fail-closed），复用 [`Self::walk_trusted_chain`]：
    ///
    /// - `peer` 不可信时忽略 XFF，返回归一化后的 `peer`；
    /// - `peer` 可信时要求整条 XFF 链合法走完：遇到不可信地址返回它；整条链都是
    ///   可信代理且至少有一跳 XFF 时返回最左边的跳（注意：把整个内网段设为可信代理时
    ///   最左跳可由客户端伪造，只应列入实际代理地址）；缺少转发头、畸形/非 UTF-8 token、
    ///   超过跳数上限、unspecified 或最终为 unspecified 时返回 `None`；
    /// - 返回的客户端 IP 一律归一化（IPv4-mapped IPv6 转 IPv4）。
    #[must_use]
    pub fn resolve_client_ip_strict(&self, peer: IpAddr, xff_headers: &[&[u8]]) -> Option<IpAddr> {
        let peer = peer.to_canonical();
        if peer.is_unspecified() {
            return None;
        }
        let (resolved, trusted_hops, complete) = self.walk_trusted_chain(peer, xff_headers);
        if trusted_hops == 0 {
            return Some(peer);
        }
        if !complete {
            return None;
        }
        if !self.is_trusted(resolved) {
            return (!resolved.is_unspecified()).then_some(resolved);
        }
        if trusted_hops > 1 {
            return (!resolved.is_unspecified()).then_some(resolved);
        }
        None
    }

    /// 统计 `peer` 一侧连续可信代理的跳数：`peer` 本身计为第 1 跳，随后按
    /// `X-Forwarded-For` 从右向左累加连续的受信 IP，遇到第一个不可信、畸形或
    /// 非 UTF-8 的 token 立即停止。`peer` 不可信时返回 0（调用方必须 fail-closed）。
    ///
    /// 与 [`Self::resolve_client_ip_bytes`] 共享同一套遍历逻辑，供
    /// `X-Forwarded-Proto` 按可信跳深度选取协议 token，避免两套解析边界漂移。
    #[must_use]
    pub fn trusted_proxy_hops(&self, peer: IpAddr, xff_headers: &[&[u8]]) -> usize {
        self.walk_trusted_chain(peer, xff_headers).1
    }

    /// 右起遍历 XFF：返回解析出的客户端 IP（与 `resolve_client_ip_bytes` 一致）、
    /// 连续可信代理跳数（含 `peer`），以及是否完整走完且没有遇到非法内容/超限。
    fn walk_trusted_chain(&self, peer: IpAddr, xff_headers: &[&[u8]]) -> (IpAddr, usize, bool) {
        let mut current = peer.to_canonical();
        if !self.is_trusted(current) {
            return (current, 0, false);
        }
        let mut trusted_hops = 1_usize;
        let mut parsed_hops = 0_usize;
        for header in xff_headers.iter().rev() {
            let Ok(header) = std::str::from_utf8(header) else {
                return (current, trusted_hops, false);
            };
            for token in header.rsplit(',') {
                if parsed_hops >= MAX_FORWARDED_HOPS {
                    return (current, trusted_hops, false);
                }
                parsed_hops += 1;
                let Some(hop) = parse_forwarded_ip(token.trim()) else {
                    return (current, trusted_hops, false);
                };
                let hop = hop.to_canonical();
                if self.is_trusted(hop) {
                    current = hop;
                    trusted_hops += 1;
                } else {
                    return (hop, trusted_hops, true);
                }
            }
        }
        (current, trusted_hops, true)
    }
}

fn parse_proxy_entry(token: &str) -> Result<IpNet> {
    if token.contains('%') {
        return Err(Error::Config(format!(
            "{TRUSTED_PROXIES_ENV} entry must not contain a zone id: {token}"
        )));
    }
    if token.contains('/') {
        let net = IpNet::from_str(token).map_err(|_| {
            Error::Config(format!(
                "{TRUSTED_PROXIES_ENV} entry must be an IP or CIDR: {token}"
            ))
        })?;
        if net.prefix_len() == 0 {
            return Err(Error::Config(format!(
                "{TRUSTED_PROXIES_ENV} must not trust every address: {token}"
            )));
        }
        if let IpNet::V6(v6) = net {
            if IpAddr::V6(v6.addr()).to_canonical().is_ipv4()
                || IpAddr::V6(v6.network()).to_canonical().is_ipv4()
            {
                return Err(Error::Config(format!(
                    "{TRUSTED_PROXIES_ENV} entry must not be an IPv4-mapped IPv6 CIDR: {token}; rewrite it as an IPv4 CIDR"
                )));
            }
        }
        if net.addr() != net.network() {
            return Err(Error::Config(format!(
                "{TRUSTED_PROXIES_ENV} entry must be a canonical CIDR without host bits: {token}; rewrite it as {}/{} or drop /{} to trust a single IP",
                net.network(),
                net.prefix_len(),
                net.prefix_len()
            )));
        }
        Ok(net)
    } else {
        let ip = IpAddr::from_str(token).map_err(|_| {
            Error::Config(format!(
                "{TRUSTED_PROXIES_ENV} entry must be an IP or CIDR: {token}"
            ))
        })?;
        Ok(IpNet::from(ip.to_canonical()))
    }
}

/// 解析单个 `X-Forwarded-For` token：仅接受裸 IP、`IPv4:port`、`[IPv6]` 与
/// `[IPv6]:port`；拒绝 hostname、`unknown`、`_hidden`、zone id、空 token 与尾随垃圾。
fn parse_forwarded_ip(token: &str) -> Option<IpAddr> {
    if token.is_empty() || token.contains('%') {
        return None;
    }
    if let Some(rest) = token.strip_prefix('[') {
        let (inside, tail) = rest.split_once(']')?;
        if !inside.contains(':') {
            return None;
        }
        let ip = Ipv6Addr::from_str(inside).ok()?;
        if tail.is_empty() {
            return Some(IpAddr::V6(ip));
        }
        let port = tail.strip_prefix(':')?;
        parse_port(port)?;
        return Some(IpAddr::V6(ip));
    }
    if let Ok(ip) = IpAddr::from_str(token) {
        return Some(ip);
    }
    let (address, port) = token.split_once(':')?;
    if address.contains(':') || port.contains(':') {
        return None;
    }
    let ip = Ipv4Addr::from_str(address).ok()?;
    parse_port(port)?;
    Some(IpAddr::V4(ip))
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = u16::from_str(raw).ok()?;
    (port > 0).then_some(port)
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::TrustedProxies;

    fn ip(raw: &str) -> IpAddr {
        raw.parse().expect("valid test ip")
    }

    #[test]
    fn empty_configuration_is_fail_closed() {
        let proxies = TrustedProxies::parse("   ").expect("blank is empty");
        assert!(!proxies.is_trusted(ip("127.0.0.1")));
        let resolved = proxies.resolve_client_ip(ip("203.0.113.9"), &["198.51.100.1"]);
        assert_eq!(resolved, ip("203.0.113.9"));
    }

    #[test]
    fn parses_single_ips_and_cidrs_for_both_families() {
        let proxies =
            TrustedProxies::parse("127.0.0.1, 10.0.0.0/8, ::1, 2001:db8::/32").expect("valid");
        assert!(proxies.is_trusted(ip("127.0.0.1")));
        assert!(proxies.is_trusted(ip("10.1.2.3")));
        assert!(proxies.is_trusted(ip("::1")));
        assert!(proxies.is_trusted(ip("2001:db8::5")));
        assert!(!proxies.is_trusted(ip("192.0.2.1")));
        assert!(!proxies.is_trusted(ip("2001:db9::1")));
    }

    #[test]
    fn rejects_invalid_entries_strictly() {
        for raw in [
            "127.0.0.1,",
            ",127.0.0.1",
            "127.0.0.1,,10.0.0.1",
            "localhost",
            "fe80::1%eth0",
            "10.0.0.0/33",
            "2001:db8::/129",
            "0.0.0.0/0",
            "::/0",
            "::ffff:127.0.0.0/104",
            "::ffff:127.0.0.1/128",
            "unknown",
        ] {
            assert!(
                TrustedProxies::parse(raw).is_err(),
                "{raw:?} must be rejected"
            );
        }
        let mapped = TrustedProxies::parse("::ffff:127.0.0.1/128");
        let message = mapped.expect_err("mapped CIDR rejected").to_string();
        assert!(message.contains("IPv4 CIDR"), "{message}");
    }

    #[test]
    fn rejects_ipv4_mapped_ipv6_cidrs_for_every_prefix_length() {
        for raw in [
            "::ffff:127.0.0.1/1",
            "::ffff:127.0.0.1/2",
            "::ffff:127.0.0.1/64",
            "::ffff:127.0.0.0/104",
            "::ffff:127.0.0.1/104",
            "::ffff:127.0.0.1/128",
        ] {
            let error = TrustedProxies::parse(raw).expect_err("mapped CIDR must be rejected");
            let message = error.to_string();
            assert!(
                message.contains("IPv4-mapped IPv6 CIDR"),
                "{raw}: {message}"
            );
        }
    }

    #[test]
    fn rejects_non_canonical_cidrs_with_host_bits() {
        for (raw, suggested) in [
            ("10.0.0.1/8", "10.0.0.0/8"),
            ("192.168.1.1/24", "192.168.1.0/24"),
            ("2001:db8::1/32", "2001:db8::/32"),
        ] {
            let error = TrustedProxies::parse(raw).expect_err("host bits CIDR must be rejected");
            let message = error.to_string();
            assert!(message.contains(suggested), "{raw}: {message}");
            assert!(message.contains("host bits"), "{raw}: {message}");
        }
        assert!(TrustedProxies::parse("10.0.0.0/8, 2001:db8::/32").is_ok());
    }

    #[test]
    fn normalizes_ipv4_mapped_ipv6() {
        let proxies = TrustedProxies::parse("127.0.0.1/32, ::ffff:10.0.0.1").expect("valid");
        assert!(proxies.is_trusted(ip("::ffff:127.0.0.1")));
        assert!(proxies.is_trusted(ip("10.0.0.1")));
        let peer: IpAddr = "::ffff:127.0.0.1".parse().expect("mapped peer");
        let resolved = proxies.resolve_client_ip(peer, &["::ffff:203.0.113.5"]);
        assert_eq!(resolved, ip("203.0.113.5"));
        let trusted_hop = proxies.resolve_client_ip(peer, &["203.0.113.7, ::ffff:10.0.0.1"]);
        assert_eq!(trusted_hop, ip("203.0.113.7"));
    }

    #[test]
    fn resolves_single_hop_and_multi_hop_chains() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["198.51.100.7"]),
            ip("198.51.100.7")
        );
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["198.51.100.7, 10.0.0.1"]),
            ip("198.51.100.7")
        );
        // 最右跳不可信：立即把它当作客户端，不继续向左。
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["203.0.113.9, 198.51.100.7"]),
            ip("198.51.100.7")
        );
    }

    #[test]
    fn traverses_multiple_xff_headers_from_the_right() {
        let proxies = TrustedProxies::parse("10.0.0.0/16").expect("valid");
        let headers = ["198.51.100.7", "10.0.0.1"];
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &headers),
            ip("198.51.100.7")
        );
    }

    #[test]
    fn non_utf8_left_xff_header_does_not_mask_right_trusted_hop() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        let dirty: &[u8] = &[0xff, 0xfe];
        let dirty_left = [dirty, b"203.0.113.7"];
        assert_eq!(
            proxies.resolve_client_ip_bytes(ip("10.0.0.2"), &dirty_left),
            ip("203.0.113.7")
        );
        let dirty_right = [b"203.0.113.7", dirty];
        assert_eq!(
            proxies.resolve_client_ip_bytes(ip("10.0.0.2"), &dirty_right),
            ip("10.0.0.2")
        );
        let dirty_left_trusted_right = [dirty, b"10.0.0.1"];
        assert_eq!(
            proxies.resolve_client_ip_bytes(ip("10.0.0.2"), &dirty_left_trusted_right),
            ip("10.0.0.1")
        );
    }

    #[test]
    fn malformed_token_stops_and_returns_last_trusted_hop() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["203.0.113.9, unknown"]),
            ip("10.0.0.2")
        );
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["unknown, 10.0.0.1"]),
            ip("10.0.0.1")
        );
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["203.0.113.9, 10.0.0.1:443"]),
            ip("203.0.113.9")
        );
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["[2001:db8::9]:8080, 10.0.0.1"]),
            ip("2001:db8::9")
        );
        assert_eq!(
            proxies.resolve_client_ip(ip("10.0.0.2"), &["[2001:db8::9], 10.0.0.1"]),
            ip("2001:db8::9")
        );
    }

    #[test]
    fn rejects_hostnames_zone_ids_and_trailing_garbage_in_xff() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        for header in [
            "203.0.113.9, evil.example",
            "203.0.113.9, fe80::1%eth0",
            "203.0.113.9, 10.0.0.1:99999",
            "203.0.113.9, 10.0.0.1:443x",
            "203.0.113.9, 10.0.0.1:0",
            "203.0.113.9, [2001:db8::1]extra",
            "203.0.113.9, ",
        ] {
            assert_eq!(
                proxies.resolve_client_ip(ip("10.0.0.2"), &[header]),
                ip("10.0.0.2"),
                "{header:?}"
            );
        }
    }

    #[test]
    fn counts_trusted_proxy_hops_from_right() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        let peer = ip("10.0.0.2");
        assert_eq!(proxies.trusted_proxy_hops(peer, &[]), 1);
        assert_eq!(proxies.trusted_proxy_hops(peer, &[b"198.51.100.7"]), 1);
        assert_eq!(
            proxies.trusted_proxy_hops(peer, &[b"198.51.100.7, 10.0.0.1"]),
            2
        );
        assert_eq!(
            proxies.trusted_proxy_hops(peer, &[b"198.51.100.7", b"10.0.0.1"]),
            2
        );
        // 最右跳不可信：它本身就是客户端，不计入可信跳。
        assert_eq!(
            proxies.trusted_proxy_hops(peer, &[b"10.0.0.1, 198.51.100.7"]),
            1
        );
        // 畸形 / 非 UTF-8 token 立即停止，只保留右侧已确认的可信跳。
        assert_eq!(proxies.trusted_proxy_hops(peer, &[b"unknown, 10.0.0.1"]), 2);
        let dirty: &[u8] = &[0xff, 0xfe];
        assert_eq!(proxies.trusted_proxy_hops(peer, &[dirty, b"10.0.0.1"]), 2);
        assert_eq!(proxies.trusted_proxy_hops(peer, &[b"10.0.0.1, unknown"]), 1);
        // 不可信 peer 不计任何可信跳。
        assert_eq!(
            proxies.trusted_proxy_hops(ip("203.0.113.9"), &[b"10.0.0.1"]),
            0
        );
        // 最多解析 64 个 XFF token：1 个 peer + 64 个可信 XFF 跳。
        let mut tokens = vec!["198.51.100.7".to_owned()];
        for _ in 0..100 {
            tokens.push("10.0.0.1".to_owned());
        }
        let header = tokens.join(", ");
        assert_eq!(proxies.trusted_proxy_hops(peer, &[header.as_bytes()]), 65);
    }

    #[test]
    fn hop_limit_is_bounded() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        let mut tokens = vec!["198.51.100.7".to_owned()];
        for _ in 0..100 {
            tokens.push("10.0.0.1".to_owned());
        }
        let header = tokens.join(", ");
        let resolved = proxies.resolve_client_ip(ip("10.0.0.2"), &[&header]);
        assert_eq!(resolved, ip("10.0.0.1"));
    }

    #[test]
    fn strict_resolution_is_fail_closed_for_trusted_proxies() {
        let proxies = TrustedProxies::parse("10.0.0.0/8").expect("valid");
        let proxy: IpAddr = "10.0.0.5".parse().expect("ip");
        let client: IpAddr = "203.0.113.7".parse().expect("ip");
        assert_eq!(proxies.resolve_client_ip_strict(proxy, &[]), None);
        assert_eq!(proxies.resolve_client_ip_strict(proxy, &[b""]), None);
        assert_eq!(
            proxies.resolve_client_ip_strict(proxy, &[b"not-an-ip"]),
            None
        );
        assert_eq!(
            proxies.resolve_client_ip_strict(proxy, &[b"10.0.0.9"]),
            Some("10.0.0.9".parse().expect("ip")),
            "all-trusted chain returns the leftmost trusted hop"
        );
        assert_eq!(proxies.resolve_client_ip_strict(proxy, &[b"0.0.0.0"]), None);
        assert_eq!(
            proxies.resolve_client_ip_strict(proxy, &[b"203.0.113.7"]),
            Some(client)
        );
        assert_eq!(
            proxies.resolve_client_ip_strict(proxy, &[b"198.51.100.1, 10.0.0.9"]),
            Some("198.51.100.1".parse().expect("ip"))
        );
        assert_eq!(
            proxies.resolve_client_ip_strict(proxy, &[b"198.51.100.1, bad"]),
            None
        );
        assert_eq!(
            proxies.resolve_client_ip_strict(client, &[b"10.0.0.9"]),
            Some(client)
        );
        let unspecified: IpAddr = "0.0.0.0".parse().expect("ip");
        assert_eq!(proxies.resolve_client_ip_strict(unspecified, &[]), None);
        let lan_proxies = TrustedProxies::parse("192.168.0.0/16").expect("valid");
        let lan_proxy: IpAddr = "192.168.0.5".parse().expect("ip");
        let lan_client: IpAddr = "192.168.1.50".parse().expect("ip");
        assert_eq!(
            lan_proxies.resolve_client_ip_strict(lan_proxy, &[b"192.168.1.50"]),
            Some(lan_client)
        );
        let many = vec!["10.0.0.1".to_owned(); 65].join(", ");
        assert_eq!(
            proxies.resolve_client_ip_strict(proxy, &[many.as_bytes()]),
            None
        );
    }
}
