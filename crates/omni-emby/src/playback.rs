//! 播放会话公共辅助：来源 IP 解析、码率估算与统一上报。
//!
//! Emby、Audiobookshelf 与 Subsonic 共用同一套实现，避免协议间边界漂移：
//! - 认证/限流仍使用带匿名哨兵的 [`resolve_client_ip`]；
//! - 播放会话必须使用 fail-closed 的 [`resolve_playback_client_ip`]，可信代理缺少
//!   转发头或内容非法时来源未知（`None`），绝不把代理自身当 LAN；
//! - 码率估算与上报各只保留这一份。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Extension};
use axum::http::{HeaderMap, HeaderValue};
use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_storage::LibraryItem;

/// 缺少 `ConnectInfo` 时使用的固定匿名限流键（绝不伪造 127.0.0.1，也不信任 XFF）。
pub const ANONYMOUS_CLIENT_IP: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

/// 认证/限流用的客户端 IP 解析（缺少 `ConnectInfo` 时返回匿名哨兵）。
///
/// 播放会话上报不得使用此函数，必须使用 [`resolve_playback_client_ip`]。
#[must_use]
pub fn resolve_client_ip(
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> IpAddr {
    let Some(Extension(ConnectInfo(address))) = peer else {
        return ANONYMOUS_CLIENT_IP;
    };
    let forwarded: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    trusted.resolve_client_ip_bytes(address.ip(), &forwarded)
}

/// 播放会话上报用的客户端 IP 解析（fail-closed）。
///
/// 缺少 `ConnectInfo`、可信代理没有合法 `X-Forwarded-For`、整条链均为可信代理
/// 或最终地址为 unspecified 时返回 `None`，调用方不得登记会话或按 LAN 处理。
#[must_use]
pub fn resolve_playback_client_ip(
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> Option<IpAddr> {
    let Extension(ConnectInfo(address)) = peer?;
    let forwarded: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    trusted
        .resolve_client_ip_strict(address.ip(), &forwarded)
        .filter(|ip| !ip.is_unspecified())
}

/// 由文件大小与时长估算码率（bps）；字段缺失或非法时返回 `None`。
#[must_use]
pub fn estimate_bitrate_bps(item: &LibraryItem) -> Option<u64> {
    let size = item.file_size?;
    let ticks = item.duration_ticks?;
    if size <= 0 || ticks <= 0 {
        return None;
    }
    let seconds = ticks as f64 / 10_000_000.0;
    let bps = (size as f64 * 8.0 / seconds).round();
    if bps.is_finite() && bps > 0.0 {
        Some((bps as u64).min(500_000_000))
    } else {
        None
    }
}

/// 播放上报模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackReportMode {
    /// 创建或续期会话（真实播放流开始、Emby 进度上报）。
    CreateOrRefresh,
    /// 只续期已存在的精确会话键，不创建新会话（ABS 进度、Subsonic `submission=false`）。
    RefreshOnly,
}

/// 轻量上报活跃播放会话；未注入注册表、来源 IP 未知或为 unspecified 时静默跳过。
///
/// 返回是否实际写入/续期了会话。
pub fn report_playback(
    tracker: Option<&Arc<PlaybackSessionTracker>>,
    session_key: &str,
    client_ip: Option<IpAddr>,
    bitrate_bps: Option<u64>,
    mode: PlaybackReportMode,
) -> bool {
    let Some(tracker) = tracker else {
        return false;
    };
    let Some(ip) = client_ip else {
        return false;
    };
    if ip.is_unspecified() {
        return false;
    }
    match mode {
        PlaybackReportMode::CreateOrRefresh => {
            tracker.report(session_key.to_owned(), ip, bitrate_bps);
            true
        }
        PlaybackReportMode::RefreshOnly => tracker.refresh(session_key, ip, bitrate_bps),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;
    use axum::http::HeaderMap;

    use super::{PlaybackReportMode, report_playback, resolve_playback_client_ip};
    use omni_core::{PlaybackSessionTracker, TrustedProxies};

    fn peer(ip: [u8; 4]) -> Option<axum::Extension<ConnectInfo<SocketAddr>>> {
        Some(axum::Extension(ConnectInfo(SocketAddr::from((ip, 40_000)))))
    }

    #[test]
    fn playback_source_ip_is_fail_closed_for_trusted_proxies() {
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
        let mut_headers = HeaderMap::new();
        let proxy = peer([10, 0, 0, 5]);
        assert_eq!(
            resolve_playback_client_ip(proxy, &mut_headers, &trusted),
            None,
            "trusted proxy without XFF is unknown"
        );
        for bad in ["not-an-ip", "10.0.0.9", "0.0.0.0", "203.0.113.10, bad"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", bad.parse().expect("header"));
            assert_eq!(
                resolve_playback_client_ip(proxy, &headers, &trusted),
                None,
                "invalid or proxy-only XFF must be unknown: {bad}"
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.10".parse().expect("header"));
        assert_eq!(
            resolve_playback_client_ip(proxy, &headers, &trusted),
            Some("203.0.113.10".parse().expect("ip"))
        );
        let untrusted = peer([198, 51, 100, 9]);
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "127.0.0.1".parse().expect("header"));
        assert_eq!(
            resolve_playback_client_ip(untrusted, &headers, &trusted),
            Some("198.51.100.9".parse().expect("ip")),
            "untrusted peer ignores XFF"
        );
        assert_eq!(
            resolve_playback_client_ip(None, &mut_headers, &trusted),
            None
        );
    }

    #[test]
    fn refresh_only_report_never_creates_a_session() {
        let tracker = std::sync::Arc::new(PlaybackSessionTracker::new());
        let ip: std::net::IpAddr = "203.0.113.10".parse().expect("ip");
        assert!(!report_playback(
            Some(&tracker),
            "abs:1",
            Some(ip),
            None,
            PlaybackReportMode::RefreshOnly
        ));
        assert!(tracker.is_empty());
        assert!(report_playback(
            Some(&tracker),
            "abs:1",
            Some(ip),
            None,
            PlaybackReportMode::CreateOrRefresh
        ));
        assert_eq!(tracker.len(), 1);
        assert!(report_playback(
            Some(&tracker),
            "abs:1",
            Some(ip),
            Some(123),
            PlaybackReportMode::RefreshOnly
        ));
        assert!(!report_playback(
            Some(&tracker),
            "abs:1",
            None,
            None,
            PlaybackReportMode::CreateOrRefresh
        ));
    }
}
