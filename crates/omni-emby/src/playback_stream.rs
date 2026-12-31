//! 播放流式响应保活守卫。
//!
//! 长连接流式传输期间，客户端可能长时间不发进度上报；若仅依赖 90 秒 TTL，
//! 播放超过 90 秒就会被误判为已结束并提前恢复限速。守卫只在读取响应体 chunk
//! 时按 30 秒节流调用 [`PlaybackSessionTracker::report`] 续期，不再在流结束或
//! 被丢弃时结束会话：流断后由 90 秒 TTL 自然过期。
//!
//! 取舍：刻意不启动独立定时任务，也不做引用计数。若连续 90 秒没有一个字节
//! 流出，说明播放器已暂停或缓冲已满，此时放开限速是期望行为；数据恢复后下一个
//! chunk 会重新登记会话，1 秒内重新限上。只有 Emby Stopped 由协议端点显式
//! 结束会话；其余情况（包括 ABS 听完、进度删除、Emby 手动标记已播放、Subsonic
//! `submission=true`）一律交给 90 秒 TTL 到期。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use futures_util::StreamExt as _;
use omni_core::PlaybackSessionTracker;

/// 生产环境流式响应续期节流间隔（30 秒）。
pub const PLAYBACK_STREAM_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// 单个流式响应的播放会话保活守卫：构造时登记一次会话，之后只在有数据流出时
/// 续期，不负责结束会话。
pub struct PlaybackStreamGuard {
    tracker: Arc<PlaybackSessionTracker>,
    session_key: String,
    client_ip: IpAddr,
    bitrate_bps: Option<u64>,
    last_refresh: Instant,
    refresh_interval: Duration,
}

impl PlaybackStreamGuard {
    /// 创建守卫并登记一次会话；续期间隔默认取 30 秒与 TTL/3 的较小值
    /// （短 TTL 测试自动适配）。
    #[must_use]
    pub fn new(
        tracker: Arc<PlaybackSessionTracker>,
        session_key: impl Into<String>,
        client_ip: IpAddr,
        bitrate_bps: Option<u64>,
    ) -> Self {
        let session_key = session_key.into();
        tracker.report(session_key.clone(), client_ip, bitrate_bps);
        let refresh_interval = PLAYBACK_STREAM_REFRESH_INTERVAL
            .min(tracker.ttl() / 3)
            .max(Duration::from_millis(1));
        Self {
            tracker,
            session_key,
            client_ip,
            bitrate_bps,
            last_refresh: Instant::now(),
            refresh_interval,
        }
    }

    /// 覆盖续期间隔（仅测试/调优使用）。
    #[must_use]
    pub fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.refresh_interval = interval.max(Duration::from_millis(1));
        self
    }

    fn refresh_if_due(&mut self) {
        if self.last_refresh.elapsed() >= self.refresh_interval {
            self.tracker
                .report(self.session_key.clone(), self.client_ip, self.bitrate_bps);
            self.last_refresh = Instant::now();
        }
    }
}

/// 用 [`PlaybackStreamGuard`] 包装流式响应体。
pub fn wrap_playback_stream_body(body: Body, guard: PlaybackStreamGuard) -> Body {
    let stream = Box::pin(body.into_data_stream());
    let wrapped =
        futures_util::stream::unfold((stream, guard), |(mut stream, mut guard)| async move {
            match stream.next().await {
                Some(item) => {
                    guard.refresh_if_due();
                    Some((item, (stream, guard)))
                }
                None => None,
            }
        });
    Body::from_stream(wrapped)
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use bytes::Bytes;
    use futures_util::stream;

    use super::*;

    fn chunk_stream(
        chunk: &'static [u8],
        count: usize,
        interval: Duration,
    ) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>> {
        stream::unfold(0usize, move |index| async move {
            if index >= count {
                return None;
            }
            tokio::time::sleep(interval).await;
            Some((Ok(Bytes::from_static(chunk)), index + 1))
        })
    }

    #[tokio::test]
    async fn guard_renews_session_across_short_ttl() {
        let tracker = Arc::new(PlaybackSessionTracker::with_limits(
            Duration::from_millis(180),
            8,
        ));
        let ip: IpAddr = "203.0.113.10".parse().expect("ip");
        let key = "subsonic:1:7";
        let guard = PlaybackStreamGuard::new(Arc::clone(&tracker), key, ip, None);
        let body = Body::from_stream(chunk_stream(b"x", 10, Duration::from_millis(60)));
        let body = wrap_playback_stream_body(body, guard);
        let mut stream = body.into_data_stream();
        let mut seen = 0usize;
        let started = Instant::now();
        while let Some(frame) = stream.next().await {
            let frame = frame.expect("frame");
            seen += 1;
            assert!(
                !tracker.is_empty(),
                "session expired mid-stream at chunk {seen}: {} bytes",
                frame.len()
            );
        }
        assert_eq!(seen, 10);
        assert!(
            started.elapsed() > Duration::from_millis(180),
            "stream must outlive the TTL to exercise renewal"
        );
        // EOF 不立即结束会话，等 90 秒（此处短 TTL）自然过期。
        assert_eq!(tracker.len(), 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(tracker.is_empty());
    }

    #[tokio::test]
    async fn guard_does_not_end_session_on_eof_or_drop() {
        let tracker = Arc::new(PlaybackSessionTracker::with_limits(
            Duration::from_secs(90),
            8,
        ));
        let ip: IpAddr = "203.0.113.10".parse().expect("ip");
        let guard = PlaybackStreamGuard::new(Arc::clone(&tracker), "abs:1", ip, None);
        let body = Body::from_stream(chunk_stream(b"y", 2, Duration::from_millis(1)));
        let body = wrap_playback_stream_body(body, guard);
        let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("body");
        assert_eq!(bytes.len(), 2);
        assert_eq!(tracker.len(), 1, "EOF must leave expiry to TTL");
        let dropped_guard = PlaybackStreamGuard::new(Arc::clone(&tracker), "abs:1", ip, None);
        drop(dropped_guard);
        assert_eq!(tracker.len(), 1, "dropping guard must not end session");
        tracker.end("abs:1");
        assert!(tracker.is_empty());
    }

    #[tokio::test]
    async fn guard_does_not_renew_without_chunks() {
        let tracker = Arc::new(PlaybackSessionTracker::with_limits(
            Duration::from_millis(120),
            8,
        ));
        let ip: IpAddr = "203.0.113.10".parse().expect("ip");
        let guard =
            PlaybackStreamGuard::new(Arc::clone(&tracker), "subsonic:1::203.0.113.10", ip, None)
                .with_refresh_interval(Duration::from_millis(10));
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(tracker.is_empty(), "no data means no renewal");
        let body = Body::from_stream(chunk_stream(b"z", 1, Duration::from_millis(1)));
        let body = wrap_playback_stream_body(body, guard);
        let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("body");
        assert_eq!(bytes.len(), 1);
    }
}
