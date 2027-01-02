//! 播放会话轻量追踪与 LAN/WAN 分类。
//!
//! 由 Emby/Subsonic/Audiobookshelf 流入口上报，供播放智能限速引擎判断当前
//! 是否存在 WAN 播放与 LAN 播放。注册表严格有界（容量上限 + 会话 TTL），
//! 过期条目在读取/写入时惰性清理，绝不无界增长。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// 播放会话默认 TTL（90 秒无心跳/流结束后过期）。
const DEFAULT_PLAYBACK_SESSION_TTL: Duration = Duration::from_secs(90);
/// 活跃播放会话注册表容量上限。
const MAX_PLAYBACK_SESSIONS: usize = 4_096;
/// 会话键最大字节数。
const MAX_SESSION_KEY_BYTES: usize = 128;

/// 判断 IP 是否属于 LAN（Loopback、RFC1918、Link-Local、IPv6 ULA）。
///
/// IPv4-mapped IPv6（如 `::ffff:192.168.1.2`）会先 `to_canonical()` 再判断。
/// 公网与 CGNAT（100.64.0.0/10）返回 `false`（WAN）。
#[must_use]
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            let segments = v6.segments();
            // fe80::/10 link-local
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            // fc00::/7 unique local address
            let unique_local = (segments[0] & 0xfe00) == 0xfc00;
            link_local || unique_local
        }
    }
}

/// 单个活跃播放会话快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackSessionSnapshot {
    /// 会话键（协议前缀 + 会话/条目标识）。
    pub session_key: String,
    /// 客户端 IP。
    pub client_ip: IpAddr,
    /// 是否 LAN 会话。
    pub is_lan: bool,
    /// 估算码率（bps）；未知为 `None`。
    pub bitrate_bps: Option<u64>,
}

#[derive(Debug, Clone)]
struct SessionEntry {
    client_ip: IpAddr,
    is_lan: bool,
    bitrate_bps: Option<u64>,
    expires_at: Instant,
    last_seen: Instant,
}

#[derive(Debug, Default)]
struct TrackerInner {
    sessions: HashMap<String, SessionEntry>,
}

/// 有界活跃播放会话注册表（可克隆共享）。
#[derive(Debug, Clone)]
pub struct PlaybackSessionTracker {
    inner: Arc<Mutex<TrackerInner>>,
    ttl: Duration,
    max_sessions: usize,
}

impl Default for PlaybackSessionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackSessionTracker {
    /// 使用默认 TTL（90s）与容量上限（4096）构造。
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_PLAYBACK_SESSION_TTL, MAX_PLAYBACK_SESSIONS)
    }

    /// 使用自定义 TTL 与容量上限构造（容量下限为 1）。
    #[must_use]
    pub fn with_limits(ttl: Duration, max_sessions: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TrackerInner::default())),
            ttl,
            max_sessions: max_sessions.max(1),
        }
    }

    /// 上报/续期一个播放会话（使用当前时刻）。
    pub fn report(
        &self,
        session_key: impl Into<String>,
        client_ip: IpAddr,
        bitrate_bps: Option<u64>,
    ) {
        self.report_at(session_key.into(), client_ip, bitrate_bps, Instant::now());
    }

    /// 上报/续期一个播放会话（显式时刻，便于测试）。
    pub fn report_at(
        &self,
        mut session_key: String,
        client_ip: IpAddr,
        bitrate_bps: Option<u64>,
        now: Instant,
    ) {
        session_key = sanitize_key(session_key);
        if session_key.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut inner, now);
        if !inner.sessions.contains_key(&session_key) && inner.sessions.len() >= self.max_sessions {
            if let Some(evict_key) = inner
                .sessions
                .iter()
                .min_by_key(|(_, entry)| (entry.expires_at, entry.last_seen))
                .map(|(key, _)| key.clone())
            {
                inner.sessions.remove(&evict_key);
            }
        }
        inner.sessions.insert(
            session_key,
            SessionEntry {
                client_ip,
                is_lan: is_lan_ip(client_ip),
                bitrate_bps,
                expires_at: now + self.ttl,
                last_seen: now,
            },
        );
    }

    /// 显式结束一个会话（例如 Emby `Sessions/Playing/Stopped`）。
    pub fn end(&self, session_key: &str) {
        let key = sanitize_key(session_key.to_owned());
        if key.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.sessions.remove(&key);
    }

    /// 仅续期一个已存在的精确会话键（不创建新会话、不覆盖 IP/LAN/码率）。
    ///
    /// 用于进度上报端点（例如 ABS 播放进度同步、Subsonic `submission=false`）：
    /// 即使请求来自另一本书/另一 track，也只延长正在播放会话的生命周期。
    pub fn renew(&self, session_key: &str) -> bool {
        self.renew_at(session_key, Instant::now())
    }

    fn renew_at(&self, session_key: &str, now: Instant) -> bool {
        let key = sanitize_key(session_key.to_owned());
        if key.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut inner, now);
        let Some(entry) = inner.sessions.get_mut(&key) else {
            return false;
        };
        entry.expires_at = now + self.ttl;
        entry.last_seen = now;
        true
    }

    /// 会话 TTL。
    #[must_use]
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// 清空全部会话。
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.sessions.clear();
    }

    /// 返回当前未过期会话快照（惰性清理过期条目）。
    #[must_use]
    pub fn snapshot(&self) -> Vec<PlaybackSessionSnapshot> {
        self.snapshot_at(Instant::now())
    }

    /// 返回指定时刻的未过期会话快照。
    #[must_use]
    pub fn snapshot_at(&self, now: Instant) -> Vec<PlaybackSessionSnapshot> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut inner, now);
        let mut sessions: Vec<PlaybackSessionSnapshot> = inner
            .sessions
            .iter()
            .map(|(key, entry)| PlaybackSessionSnapshot {
                session_key: key.clone(),
                client_ip: entry.client_ip,
                is_lan: entry.is_lan,
                bitrate_bps: entry.bitrate_bps,
            })
            .collect();
        sessions.sort_by(|a, b| a.session_key.cmp(&b.session_key));
        sessions
    }

    /// 当前未过期会话的 WAN/LAN 数量与 WAN 总码率，不复制或排序会话键。
    #[must_use]
    pub fn summary(&self, default_wan_bitrate_bps: u64) -> (usize, usize, u64) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut inner, Instant::now());
        let mut wan = 0usize;
        let mut lan = 0usize;
        let mut total = 0u64;
        for entry in inner.sessions.values() {
            if entry.is_lan {
                lan += 1;
            } else {
                wan += 1;
                total = total.saturating_add(
                    entry
                        .bitrate_bps
                        .filter(|value| *value > 0)
                        .unwrap_or(default_wan_bitrate_bps),
                );
            }
        }
        (wan, lan, total)
    }

    /// 当前未过期会话数量。
    #[must_use]
    pub fn len(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut inner, Instant::now());
        inner.sessions.len()
    }

    /// 是否没有活跃会话。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn sanitize_key(mut key: String) -> String {
    key.retain(|ch| !ch.is_control());
    if key.len() > MAX_SESSION_KEY_BYTES {
        let mut end = MAX_SESSION_KEY_BYTES;
        while !key.is_char_boundary(end) {
            end -= 1;
        }
        key.truncate(end);
    }
    key
}

fn prune_expired(inner: &mut TrackerInner, now: Instant) {
    inner.sessions.retain(|_, entry| entry.expires_at > now);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn lan_classification_handles_ranges_and_mapped_ipv6() {
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(172, 31, 255, 254))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(is_lan_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
        assert!(is_lan_ip("::1".parse().expect("ipv6 loopback")));
        assert!(is_lan_ip("fe80::1".parse().expect("ipv6 link local")));
        assert!(is_lan_ip("fc00::1".parse().expect("ipv6 ula")));
        assert!(is_lan_ip("fd12:3456::1".parse().expect("ipv6 ula")));
        assert!(is_lan_ip(
            "::ffff:192.168.1.10".parse().expect("mapped ipv6")
        ));
        assert!(is_lan_ip("::ffff:10.0.0.5".parse().expect("mapped ipv6")));
        assert!(!is_lan_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_lan_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_lan_ip(
            "2001:4860:4860::8888".parse().expect("public v6")
        ));
        assert!(!is_lan_ip(
            "::ffff:8.8.8.8".parse::<IpAddr>().expect("mapped public")
        ));
    }

    #[test]
    fn tracker_expires_and_is_bounded() {
        let tracker = PlaybackSessionTracker::with_limits(Duration::from_secs(90), 2);
        let start = Instant::now();
        tracker.report_at(
            "a".to_owned(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
            None,
            start,
        );
        tracker.report_at(
            "b".to_owned(),
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            Some(1),
            start,
        );
        assert_eq!(tracker.snapshot_at(start).len(), 2);
        tracker.report_at(
            "c".to_owned(),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            None,
            start,
        );
        let snapshot = tracker.snapshot_at(start);
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot.iter().any(|s| s.session_key == "c"));
        // TTL 到期后自动过期。
        let later = start + Duration::from_secs(91);
        assert!(tracker.snapshot_at(later).is_empty());
    }

    #[test]
    fn session_keys_truncate_to_128_bytes_at_char_boundary() {
        let tracker = PlaybackSessionTracker::with_limits(Duration::from_secs(90), 8);
        let start = Instant::now();
        let prefix = "x".repeat(MAX_SESSION_KEY_BYTES);
        let wan: IpAddr = "203.0.113.7".parse().expect("ip");
        let lan: IpAddr = "198.51.100.8".parse().expect("ip");
        tracker.report_at(format!("{prefix}first"), wan, None, start);
        tracker.report_at(format!("{prefix}second"), lan, None, start);
        let snapshot = tracker.snapshot_at(start);
        assert_eq!(
            snapshot.len(),
            1,
            "keys sharing the first 128 bytes must merge"
        );
        assert_eq!(snapshot[0].session_key, prefix);

        let truncated = sanitize_key("界".repeat(100));
        assert_eq!(truncated.len(), 126);
        assert_eq!(truncated.chars().count(), 42);
    }

    #[test]
    fn renew_extends_ttl_without_overwriting_client_ip_or_bitrate_and_never_creates() {
        let tracker = PlaybackSessionTracker::with_limits(Duration::from_secs(90), 8);
        let lan: IpAddr = "192.168.1.20".parse().expect("ip");
        let wan: IpAddr = "203.0.113.20".parse().expect("ip");
        assert!(!tracker.renew("abs:1"));
        assert!(tracker.is_empty());

        let start = Instant::now();
        tracker.report_at("abs:1".to_owned(), wan, Some(240), start);
        tracker.report_at("abs:2".to_owned(), lan, Some(120), start);

        // 精确匹配 abs:1：只延长 TTL，不覆盖 IP/LAN/码率，也不触碰其他会话。
        let renewed_at = start + Duration::from_secs(60);
        assert!(tracker.renew_at("abs:1", renewed_at));
        assert!(
            !tracker.renew("abs:"),
            "prefix must not match an existing key"
        );
        let snapshot = tracker.snapshot_at(renewed_at);
        let first = snapshot
            .iter()
            .find(|session| session.session_key == "abs:1")
            .expect("exact key");
        assert_eq!(first.client_ip, wan);
        assert!(!first.is_lan);
        assert_eq!(first.bitrate_bps, Some(240));
        let second = snapshot
            .iter()
            .find(|session| session.session_key == "abs:2")
            .expect("other key");
        assert_eq!(second.client_ip, lan);
        assert!(second.is_lan);
        assert_eq!(second.bitrate_bps, Some(120));

        // 原 TTL 到期后 abs:1 仍在（续到 renewed_at + 90s），abs:2 已过期。
        assert_eq!(
            tracker.snapshot_at(start + Duration::from_secs(91)).len(),
            1
        );
        // 续期后的 TTL 到期即过期：renew 自身先清理过期条目，不复活旧会话。
        assert!(!tracker.renew_at("abs:1", renewed_at + Duration::from_secs(91)));
        assert!(
            tracker
                .snapshot_at(renewed_at + Duration::from_secs(90))
                .is_empty()
        );
        assert!(tracker.is_empty());

        // 显式结束的会话同样不可续活，且 renew 不会重建它。
        tracker.report("abs:3", lan, Some(80));
        tracker.end("abs:3");
        assert!(!tracker.renew("abs:3"));
        assert!(tracker.is_empty());
    }
}
