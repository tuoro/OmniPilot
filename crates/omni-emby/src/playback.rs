//! 播放会话公共辅助：来源 IP 解析、码率估算与统一上报。
//!
//! Emby、Audiobookshelf 与 Subsonic 共用同一套实现，避免协议间边界漂移：
//! - 认证/限流仍使用带匿名哨兵的 [`resolve_client_ip`]；
//! - 播放会话必须使用 fail-closed 的 [`resolve_playback_client_ip`]，可信代理缺少
//!   转发头或内容非法时来源未知（`None`），绝不把代理自身当 LAN；
//! - 码率估算与流式响应包装（登记一次 + 守卫 + 拆包）各只保留这一份。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Extension};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_storage::LibraryItem;

use crate::playback_stream::{PlaybackStreamGuard, wrap_playback_stream_body};

/// 缺少 `ConnectInfo` 时使用的固定匿名限流键（绝不伪造 127.0.0.1，也不信任 XFF）。
pub(crate) const ANONYMOUS_CLIENT_IP: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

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
/// 缺少 `ConnectInfo`、可信代理没有合法 `X-Forwarded-For`、整条链无法合法走完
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
    trusted.resolve_client_ip_strict(address.ip(), &forwarded)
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

/// 处理播放流响应：注册表或来源 IP 缺失时原样返回；否则登记一次会话、建立
/// 只在数据流出时续期的守卫，并包装响应体。
///
/// `unspecified` 已由 [`resolve_playback_client_ip`] 在严格解析中过滤，这里不再
/// 重复判断。
pub fn wrap_playback_response(
    response: Response,
    tracker: Option<&Arc<PlaybackSessionTracker>>,
    session_key: &str,
    client_ip: Option<IpAddr>,
    bitrate_bps: Option<u64>,
) -> Response {
    let (Some(tracker), Some(ip)) = (tracker, client_ip) else {
        return response;
    };
    let guard = PlaybackStreamGuard::new(Arc::clone(tracker), session_key, ip, bitrate_bps);
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, wrap_playback_stream_body(body, guard))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;

    use super::{resolve_playback_client_ip, wrap_playback_response};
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
        for bad in ["not-an-ip", "0.0.0.0", "203.0.113.10, bad", "bad, 10.0.0.9"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", bad.parse().expect("header"));
            assert_eq!(
                resolve_playback_client_ip(proxy, &headers, &trusted),
                None,
                "invalid XFF must be unknown: {bad}"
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
    fn all_trusted_lan_proxy_chain_resolves_lan_client() {
        let trusted = TrustedProxies::parse("192.168.0.0/16").expect("trusted");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "192.168.1.50".parse().expect("header"));
        let ip = resolve_playback_client_ip(peer([192, 168, 0, 5]), &headers, &trusted)
            .expect("LAN client resolves");
        assert_eq!(ip, "192.168.1.50".parse::<std::net::IpAddr>().expect("ip"));
        assert!(omni_core::is_lan_ip(ip));
        let tracker = Arc::new(PlaybackSessionTracker::new());
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .expect("response");
        let _ = wrap_playback_response(response, Some(&tracker), "emby:1", Some(ip), None);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(snapshot[0].is_lan, "LAN playback must register as LAN");
    }

    #[test]
    fn wrap_playback_response_registers_once_and_wraps_only_when_tracker_and_ip_exist() {
        let tracker = Arc::new(PlaybackSessionTracker::new());
        let ip: std::net::IpAddr = "203.0.113.10".parse().expect("ip");
        let response = || {
            Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())
                .expect("response")
        };

        let untouched = wrap_playback_response(response(), None, "abs:1", Some(ip), Some(42));
        assert_eq!(untouched.status(), StatusCode::OK);
        let untouched = wrap_playback_response(response(), Some(&tracker), "abs:1", None, Some(42));
        assert_eq!(untouched.status(), StatusCode::OK);
        assert!(
            tracker.is_empty(),
            "missing tracker or IP leaves response untouched"
        );

        let wrapped =
            wrap_playback_response(response(), Some(&tracker), "abs:1", Some(ip), Some(42));
        assert_eq!(wrapped.status(), StatusCode::OK);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.len(), 1, "wrapping registers exactly once");
        assert_eq!(snapshot[0].session_key, "abs:1");
        assert_eq!(snapshot[0].bitrate_bps, Some(42));
    }
}
