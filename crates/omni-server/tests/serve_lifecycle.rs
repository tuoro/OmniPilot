//! 服务启动生命周期回归测试：监听端口绑定失败必须在 `init_state` 之前快速返回。

use omni_core::AppConfig;
use omni_server::serve;

#[tokio::test]
async fn emby_bind_failure_returns_before_initializing_state() {
    let dir = std::env::temp_dir().join(format!(
        "omnipilot-serve-bind-fail-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp data dir");
    // 占用一个端口作为 Emby 绑定地址，使第二个绑定必然失败。
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy port");
    let emby_addr = occupied.local_addr().expect("occupied addr");

    let config = AppConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir: dir.clone(),
        emby_enabled: true,
        emby_bind: emby_addr.to_string(),
        ..AppConfig::default()
    };

    let result = serve(config).await;
    assert!(result.is_err(), "occupied emby port must fail serve()");
    assert_eq!(
        std::fs::read_dir(&dir).expect("read data dir").count(),
        0,
        "init_state must not run when a listener bind fails"
    );
    drop(occupied);
    std::fs::remove_dir_all(&dir).expect("cleanup temp data dir");
}
