//! 服务启动生命周期回归测试：监听端口绑定失败必须在 `init_state` 之前快速返回；
//! 未启用的可选协议（Subsonic / Audiobookshelf）不得占用端口或触发初始化前绑定；
//! 多监听模式下外部停机信号必须启动有界宽限期，不能被卡在优雅停机里的慢速客户端挂住。

use std::future::Future;
use std::net::TcpListener;
use std::pin::Pin;
use std::time::Duration;

use omni_core::AppConfig;
use omni_server::{drive_services, serve};

fn temp_data_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnipilot-serve-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp data dir");
    dir
}

async fn assert_bind_failure_before_init(config: AppConfig, label: &str) {
    let dir = config.data_dir.clone();
    let result = serve(config).await;
    assert!(result.is_err(), "occupied {label} port must fail serve()");
    assert_eq!(
        std::fs::read_dir(&dir).expect("read data dir").count(),
        0,
        "init_state must not run when the {label} listener bind fails"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup temp data dir");
}

#[tokio::test]
async fn emby_bind_failure_returns_before_initializing_state() {
    let dir = temp_data_dir("bind-fail-emby");
    // 占用一个端口作为 Emby 绑定地址，使第二个绑定必然失败。
    let occupied = TcpListener::bind("127.0.0.1:0").expect("occupy port");
    let emby_addr = occupied.local_addr().expect("occupied addr");

    let config = AppConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: dir,
        emby_enabled: true,
        emby_bind: emby_addr.to_string(),
        ..AppConfig::default()
    };
    assert_bind_failure_before_init(config, "emby").await;
    drop(occupied);
}

#[tokio::test]
async fn subsonic_bind_failure_returns_before_initializing_state() {
    let dir = temp_data_dir("bind-fail-subsonic");
    let occupied = TcpListener::bind("127.0.0.1:0").expect("occupy port");
    let addr = occupied.local_addr().expect("occupied addr");

    let config = AppConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: dir,
        subsonic_enabled: true,
        subsonic_bind: addr.to_string(),
        ..AppConfig::default()
    };
    assert_bind_failure_before_init(config, "subsonic").await;
    drop(occupied);
}

#[tokio::test]
async fn abs_bind_failure_returns_before_initializing_state() {
    let dir = temp_data_dir("bind-fail-abs");
    let occupied = TcpListener::bind("127.0.0.1:0").expect("occupy port");
    let addr = occupied.local_addr().expect("occupied addr");

    let config = AppConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: dir,
        abs_enabled: true,
        abs_bind: addr.to_string(),
        ..AppConfig::default()
    };
    assert_bind_failure_before_init(config, "abs").await;
    drop(occupied);
}

#[tokio::test]
async fn disabled_subsonic_and_abs_never_bind_their_ports() {
    let dir = temp_data_dir("disabled-no-bind");
    // 即使绑定地址已被占用（甚至非法），禁用状态下也不得尝试绑定。
    let occupied_subsonic = TcpListener::bind("127.0.0.1:0").expect("occupy subsonic port");
    let occupied_abs = TcpListener::bind("127.0.0.1:0").expect("occupy abs port");
    let subsonic_addr = occupied_subsonic.local_addr().expect("subsonic addr");
    let abs_addr = occupied_abs.local_addr().expect("abs addr");

    let config = AppConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: dir.clone(),
        emby_enabled: false,
        subsonic_enabled: false,
        subsonic_bind: subsonic_addr.to_string(),
        abs_enabled: false,
        abs_bind: abs_addr.to_string(),
        ..AppConfig::default()
    };
    assert!(!config.subsonic_enabled && !config.abs_enabled);
    // `serve` future 不是 Send（sqlx 迁移泛型），在本地任务上以超时驱动：
    // 若禁用的协议仍尝试绑定被占用的端口，serve 会立即返回 Err 而不是超时。
    let outcome = tokio::time::timeout(Duration::from_secs(3), serve(config)).await;
    assert!(
        outcome.is_err(),
        "serve() must keep running (not fail binding disabled optional protocols): {outcome:?}"
    );
    assert!(
        dir.join("omnipilot.db").exists(),
        "serve() must reach init_state when Subsonic/ABS are disabled even if their bind addresses are occupied"
    );
    drop(occupied_subsonic);
    drop(occupied_abs);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 慢速流式客户端可让监听永远卡在优雅停机里：共享停机标志（模拟 SIGTERM 已送达）
/// 置真后，`drive_services` 必须立即启动有界宽限期并中止不退出、无视停机信号的监听，
/// 而不是无限期阻塞在 `join_next()` 上（旧实现会永久挂住）。
#[tokio::test]
async fn shutdown_signal_bounds_grace_when_listeners_never_exit() {
    type ServiceFuture = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    // 两个监听都忽略停机信号、永远不自行退出（相当于被慢速流式客户端拖住）。
    let services: Vec<(&'static str, ServiceFuture)> = vec![
        (
            "slow-stream-a",
            Box::pin(std::future::pending::<std::io::Result<()>>()),
        ),
        (
            "slow-stream-b",
            Box::pin(std::future::pending::<std::io::Result<()>>()),
        ),
    ];
    // 模拟 SIGTERM：稍后把共享停机标志置为 true。
    let signal_tx = shutdown_tx.clone();
    let signaller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = signal_tx.send(true);
    });
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        drive_services(services, &shutdown_tx, Duration::from_millis(100)),
    )
    .await
    .expect("shutdown signal must start the bounded grace deadline instead of waiting forever");
    signaller.await.expect("signaller task must finish");
    assert!(
        outcome.is_ok(),
        "aborting stuck listeners after the grace deadline is a normal shutdown: {outcome:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "stuck listeners must be aborted after the bounded grace period"
    );
    assert!(
        *shutdown_tx.borrow(),
        "shutdown flag must remain true after the grace deadline"
    );
}
