//! SQLite WAL 读/写连接池分离集成测试。
//!
//! 覆盖：只读池写入拒绝、写事务期间读池非阻塞快照读、16 写 + 8 读高并发
//! 零 `SQLITE_BUSY`/死锁压测、`migrate_credentials` 与读池启动兼容、以及
//! `:memory:` 库复用写池的读写回退。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use omni_storage::{
    BuiltinModulePatch, BuiltinModuleRepo, CredentialVault, Database, LibraryItemFilter,
    LibraryItemType, LibraryRepo, LibraryRootKind, Markers, McpAuditRepo, MetadataCacheRepo,
    NewLibraryItem, NewLibraryRoot, NewMcpAuditLog, NewNotificationChannel, NewSite, NewUser,
    NewWebhook, NotificationChannelPatch, NotificationChannelRepo, NotificationKind, PlayStateRepo,
    SiteRepo, SiteStatisticRepo, StorageError, UserRepo, WebhookPatch, WebhookRepo, unix_now,
};
use sqlx::Row as _;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-storage-rw-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn cwd_entries() -> BTreeSet<PathBuf> {
    std::fs::read_dir(std::env::current_dir().expect("current dir"))
        .expect("current dir readable")
        .map(|entry| entry.expect("cwd entry").path())
        .collect()
}

fn assert_no_new_cwd_entries(label: &str, before: &BTreeSet<PathBuf>) {
    let created: Vec<PathBuf> = cwd_entries().difference(before).cloned().collect();
    assert!(
        created.is_empty(),
        "{label}: unexpected files created in cwd: {created:?}"
    );
}

fn assert_path_absent(label: &str, path: &std::path::Path) {
    assert!(
        std::fs::symlink_metadata(path).is_err(),
        "{label}: unexpected filesystem entry at {}",
        path.display()
    );
}

/// 断言真实文件库已收紧到 0600（Unix），读池是独立的只读池且拒绝写入。
async fn assert_file_database_is_secure_and_read_only(
    label: &str,
    database: &Database,
    db_path: &std::path::Path,
) {
    assert!(
        db_path.is_file(),
        "{label}: database file must exist at {}",
        db_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(db_path)
            .expect("database metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "{label}: database file must be tightened to 0600"
        );
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = db_path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar = PathBuf::from(sidecar);
            if sidecar.exists() {
                let mode = std::fs::metadata(&sidecar)
                    .expect("sidecar metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{label}: {} must be 0600", sidecar.display());
            }
        }
    }
    let query_only: i64 = sqlx::query_scalar("PRAGMA query_only")
        .fetch_one(database.read_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: read pool query_only: {error}"));
    assert_eq!(
        query_only, 1,
        "{label}: read_pool must stay read-only for a real file database"
    );
    let insert_error =
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('readonly.file.probe', '1')")
            .execute(database.read_pool())
            .await
            .expect_err("read_pool must reject writes for a real file database");
    let message = insert_error.to_string().to_lowercase();
    assert!(
        message.contains("readonly") || message.contains("read-only"),
        "{label}: unexpected read-only error: {insert_error}"
    );
}

/// 断言真实文件库的读池可见写池数据，且 `PRAGMA database_list` 报告 main 为真实文件。
async fn assert_real_file_database(label: &str, url: &str, db_path: &std::path::Path) {
    let database = Database::init(url, 4)
        .await
        .unwrap_or_else(|error| panic!("{label}: database initializes: {error}"));
    assert_file_database_is_secure_and_read_only(label, &database, db_path).await;

    // 写池写入后读池可见，证明读写两池指向同一个真实文件。
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('normal.file.probe', '1')")
        .execute(database.write_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: write_pool insert: {error}"));
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'normal.file.probe'")
            .fetch_optional(database.read_pool())
            .await
            .unwrap_or_else(|error| panic!("{label}: read_pool select: {error}"));
    assert_eq!(
        value.as_deref(),
        Some("1"),
        "{label}: read_pool must see write_pool data"
    );
    let main_file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(database.write_pool())
            .await
            .unwrap_or_else(|error| panic!("{label}: database_list: {error}"));
    assert!(
        !main_file.is_empty(),
        "{label}: file database must report a non-empty main file"
    );
    database.close().await;
}

async fn init_file_db(label: &str, read_connections: u32) -> (Database, CredentialVault, TempDir) {
    let dir = TempDir::new(label);
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), read_connections)
        .await
        .expect("database initializes");
    let vault = CredentialVault::generate().expect("vault generates");
    (database, vault, dir)
}

fn new_user(name: &str) -> NewUser {
    NewUser {
        name: name.to_owned(),
        email: Some(format!("{name}@example.com")),
        hashed_password: None,
        is_active: true,
        is_superuser: false,
        avatar: None,
        is_otp: false,
        otp_secret: None,
    }
}

fn new_site(name: &str, domain: &str) -> NewSite {
    NewSite {
        name: name.to_owned(),
        domain: domain.to_owned(),
        url: format!("https://{domain}"),
        priority: 1,
        rss: None,
        cookie: None,
        ua: None,
        apikey: None,
        token: None,
        filter: None,
        note: None,
        limit_interval: None,
        limit_count: None,
        limit_seconds: None,
        timeout: 15,
        is_active: true,
    }
}

/// 占用写池唯一连接并持有 `BEGIN IMMEDIATE` 事务，用于让并发 RMW 任务暴露
/// 陈旧读窗口：修复前的实现会在只读池完成读后排队等写连接，修复后的实现则在
/// 写池事务入口排队，二者都在阻塞事务释放后继续。
async fn block_write_pool(database: &Database) -> sqlx::pool::PoolConnection<sqlx::Sqlite> {
    let mut blocker = database
        .write_pool()
        .acquire()
        .await
        .expect("blocker acquires the single write connection");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *blocker)
        .await
        .expect("blocker begins immediate transaction");
    blocker
}

async fn release_blocker(mut blocker: sqlx::pool::PoolConnection<sqlx::Sqlite>) {
    sqlx::query("ROLLBACK")
        .execute(&mut *blocker)
        .await
        .expect("blocker rolls back");
    drop(blocker);
}

/// 让已派发的并发任务跑到阻塞点（陈旧读完成或 `BEGIN IMMEDIATE` 排队）后再
/// 释放写池。测试运行时为单线程 tokio runtime，sleep 会让出调度权。
async fn wait_for_blocked_writers() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn read_pool_rejects_writes_and_write_pool_is_single_connection() {
    let (database, _vault, _dir) = init_file_db("readonly", 4).await;

    // 读池连接以 read_only + query_only 打开，写 PRAGMA 不会在只读连接上执行。
    let query_only: i64 = sqlx::query_scalar("PRAGMA query_only")
        .fetch_one(database.read_pool())
        .await
        .expect("read pool query_only");
    assert_eq!(
        query_only, 1,
        "read_pool must enforce PRAGMA query_only = ON"
    );
    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(database.read_pool())
        .await
        .expect("read pool foreign_keys");
    assert_eq!(foreign_keys, 1);
    let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(database.read_pool())
        .await
        .expect("read pool busy_timeout");
    assert_eq!(busy_timeout, 5_000);
    let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(database.read_pool())
        .await
        .expect("read pool temp_store");
    assert_eq!(temp_store, 2, "temp_store must be MEMORY on read pool");

    let insert_error =
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('readonly.probe', '1')")
            .execute(database.read_pool())
            .await
            .expect_err("read_pool must reject INSERT");
    let insert_message = insert_error.to_string().to_lowercase();
    assert!(
        insert_message.contains("readonly") || insert_message.contains("read-only"),
        "unexpected read-only INSERT error: {insert_error}"
    );

    let create_error = sqlx::query("CREATE TABLE readonly_probe (id INTEGER PRIMARY KEY)")
        .execute(database.read_pool())
        .await
        .expect_err("read_pool must reject CREATE TABLE");
    let create_message = create_error.to_string().to_lowercase();
    assert!(
        create_message.contains("readonly") || create_message.contains("read-only"),
        "unexpected read-only CREATE TABLE error: {create_error}"
    );

    // 写池写入后读池立即可见。
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('readonly.probe', '1')")
        .execute(database.write_pool())
        .await
        .expect("write pool insert");
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'readonly.probe'")
            .fetch_optional(database.read_pool())
            .await
            .expect("read pool select");
    assert_eq!(value.as_deref(), Some("1"));

    // 写池单连接：持有写事务连接时，第二个写连接必须排队等待。
    let mut writer = database
        .write_pool()
        .acquire()
        .await
        .expect("single write connection");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .expect("begin immediate");
    let health = tokio::time::timeout(Duration::from_millis(500), database.health_check())
        .await
        .expect("health_check must not block behind an active write transaction");
    health.expect("health_check succeeds on read pool");
    let second =
        tokio::time::timeout(Duration::from_millis(200), database.write_pool().acquire()).await;
    assert!(
        second.is_err(),
        "write_pool must expose exactly one connection (second acquire must wait)"
    );
    sqlx::query("ROLLBACK")
        .execute(&mut *writer)
        .await
        .expect("rollback writer");
    drop(writer);

    // 队列释放后写池仍可正常写入。
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('readonly.after', '2')")
        .execute(database.write_pool())
        .await
        .expect("write pool remains usable after queued acquire timeout");
    database.close().await;
}

#[tokio::test]
async fn read_pool_sees_pre_commit_snapshot_without_blocking_during_write_transaction() {
    let (database, _vault, _dir) = init_file_db("snapshot", 4).await;
    // 预热读池连接，避免首次打开只读连接的开销干扰时延断言。
    let _: i64 = sqlx::query_scalar("SELECT 1")
        .fetch_one(database.read_pool())
        .await
        .expect("warm read pool");

    let mut writer = database
        .write_pool()
        .acquire()
        .await
        .expect("writer connection");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .expect("begin immediate");
    sqlx::query(
        "INSERT INTO system_settings (key, value) VALUES ('wal.visibility', 'uncommitted')",
    )
    .execute(&mut *writer)
    .await
    .expect("uncommitted insert");

    let started = Instant::now();
    let before: Option<String> = tokio::time::timeout(
        Duration::from_millis(500),
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'wal.visibility'")
            .fetch_optional(database.read_pool()),
    )
    .await
    .expect("read_pool SELECT must not block while write transaction is open")
    .expect("read_pool SELECT succeeds");
    let elapsed = started.elapsed();
    assert!(
        before.is_none(),
        "uncommitted row must not be visible to read_pool: {before:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "read_pool SELECT took {elapsed:?}, must return immediately"
    );

    sqlx::query("COMMIT")
        .execute(&mut *writer)
        .await
        .expect("commit write transaction");
    drop(writer);

    let after: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'wal.visibility'")
            .fetch_optional(database.read_pool())
            .await
            .expect("post-commit read_pool SELECT");
    assert_eq!(
        after.as_deref(),
        Some("uncommitted"),
        "committed row must be visible to read_pool"
    );
    database.close().await;
}

#[tokio::test]
async fn concurrent_writers_and_readers_have_zero_lock_errors_and_exact_counts() {
    const WRITERS: usize = 16;
    const READERS: usize = 8;
    const ITERATIONS: usize = 20;

    let (database, vault, _dir) = init_file_db("stress", 4).await;
    let pools = database.pools();

    let sites = SiteRepo::new(pools.clone(), vault.clone());
    let seed_site = sites
        .create(&new_site("Stats Seed", "stats.example.com"))
        .await
        .expect("seed site creates");
    let library = LibraryRepo::new(pools.clone());
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Stress Root".to_owned(),
            kind: LibraryRootKind::Movies,
            path: "/stress".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("stress root creates");
    let users = UserRepo::new(pools.clone(), vault.clone());
    let cache = MetadataCacheRepo::new(pools.clone());
    let stats = SiteStatisticRepo::new(pools.clone());
    let mcp_audit = McpAuditRepo::new(pools.clone());
    let play_states = PlayStateRepo::new(pools.clone());

    let done = Arc::new(AtomicBool::new(false));
    let mut writer_handles = Vec::with_capacity(WRITERS);
    for writer in 0..WRITERS {
        let users = users.clone();
        let cache = cache.clone();
        let sites = sites.clone();
        let stats = stats.clone();
        let mcp_audit = mcp_audit.clone();
        let library = library.clone();
        let play_states = play_states.clone();
        let seed_site_id = seed_site.id;
        let root_id = root.id;
        writer_handles.push(tokio::spawn(async move {
            for iter in 0..ITERATIONS {
                let user = users
                    .create(&new_user(&format!("stress-user-{writer}-{iter}")))
                    .await
                    .map_err(|error| format!("user create w{writer} i{iter}: {error}"))?;
                cache
                    .put(
                        &format!("stress-key-{writer}-{iter}"),
                        "stress-payload",
                        Duration::from_secs(3_600),
                    )
                    .await
                    .map_err(|error| format!("cache put w{writer} i{iter}: {error}"))?;
                sites
                    .create(&new_site(
                        &format!("Stress Site {writer}-{iter}"),
                        &format!("stress-{writer}-{iter}.example.com"),
                    ))
                    .await
                    .map_err(|error| format!("site create w{writer} i{iter}: {error}"))?;
                // 直接覆盖此前使用 BEGIN DEFERRED 的 update_priorities 路径。
                sites
                    .update_priorities(&[(
                        seed_site_id,
                        i64::try_from(writer * ITERATIONS + iter + 1).unwrap_or(i64::MAX),
                    )])
                    .await
                    .map_err(|error| format!("update_priorities w{writer} i{iter}: {error}"))?;
                stats
                    .record_outcome(
                        "stats.example.com",
                        (writer + iter) % 2 == 0,
                        u64::try_from(iter).unwrap_or(0) + 10,
                    )
                    .await
                    .map_err(|error| format!("record_outcome w{writer} i{iter}: {error}"))?;
                mcp_audit
                    .insert(&NewMcpAuditLog {
                        key_id: None,
                        user_id: None,
                        method: "tools/call".to_owned(),
                        tool_name: Some("stress".to_owned()),
                        status: "ok".to_owned(),
                        error_code: None,
                        duration_ms: 1,
                        authenticated: true,
                    })
                    .await
                    .map_err(|error| format!("mcp audit insert w{writer} i{iter}: {error}"))?;
                let item = library
                    .upsert_item(&NewLibraryItem::new(
                        root_id,
                        LibraryItemType::Movie,
                        format!("Stress Item {writer}-{iter}"),
                        format!("/stress/{writer}-{iter}.mkv"),
                    ))
                    .await
                    .map_err(|error| format!("library upsert w{writer} i{iter}: {error}"))?;
                play_states
                    .upsert_progress(
                        user.id,
                        item.id,
                        Some(i64::try_from(iter + 1).unwrap_or(1) * 1_000),
                    )
                    .await
                    .map_err(|error| format!("play state upsert w{writer} i{iter}: {error}"))?;
            }
            Ok::<(), String>(())
        }));
    }

    let mut reader_handles = Vec::with_capacity(READERS);
    for _reader in 0..READERS {
        let users = users.clone();
        let cache = cache.clone();
        let sites = sites.clone();
        let stats = stats.clone();
        let mcp_audit = mcp_audit.clone();
        let library = library.clone();
        let play_states = play_states.clone();
        let done = Arc::clone(&done);
        reader_handles.push(tokio::spawn(async move {
            let mut loops = 0_usize;
            loop {
                users
                    .count()
                    .await
                    .map_err(|error| format!("read users.count: {error}"))?;
                users
                    .list(Some(1), Some(20))
                    .await
                    .map_err(|error| format!("read users.list: {error}"))?;
                users
                    .get_by_name("stress-user-0-0")
                    .await
                    .map_err(|error| format!("read users.get_by_name: {error}"))?;
                cache
                    .count()
                    .await
                    .map_err(|error| format!("read cache.count: {error}"))?;
                cache
                    .get("stress-key-0-0")
                    .await
                    .map_err(|error| format!("read cache.get: {error}"))?;
                stats
                    .get_by_domain("stats.example.com")
                    .await
                    .map_err(|error| format!("read stats.get_by_domain: {error}"))?;
                stats
                    .list_page(1, 20)
                    .await
                    .map_err(|error| format!("read stats.list_page: {error}"))?;
                sites
                    .list_page(1, 20)
                    .await
                    .map_err(|error| format!("read sites.list_page: {error}"))?;
                sites
                    .list_all()
                    .await
                    .map_err(|error| format!("read sites.list_all: {error}"))?;
                mcp_audit
                    .count()
                    .await
                    .map_err(|error| format!("read mcp_audit.count: {error}"))?;
                mcp_audit
                    .list_page(None, 1, 20)
                    .await
                    .map_err(|error| format!("read mcp_audit.list_page: {error}"))?;
                library
                    .list_roots()
                    .await
                    .map_err(|error| format!("read library.list_roots: {error}"))?;
                library
                    .count_items(&LibraryItemFilter::default())
                    .await
                    .map_err(|error| format!("read library.count_items: {error}"))?;
                play_states
                    .list_recent(1, 10)
                    .await
                    .map_err(|error| format!("read play_states.list_recent: {error}"))?;
                loops += 1;
                if done.load(Ordering::SeqCst) && loops >= 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Ok::<usize, String>(loops)
        }));
    }

    let writer_results = tokio::time::timeout(Duration::from_secs(90), async {
        let mut results = Vec::with_capacity(WRITERS);
        for handle in writer_handles {
            results.push(handle.await.expect("writer task joins"));
        }
        results
    })
    .await
    .expect("writers must not deadlock");
    done.store(true, Ordering::SeqCst);
    let reader_results = tokio::time::timeout(Duration::from_secs(30), async {
        let mut results = Vec::with_capacity(READERS);
        for handle in reader_handles {
            results.push(handle.await.expect("reader task joins"));
        }
        results
    })
    .await
    .expect("readers must not deadlock");

    let mut errors: Vec<String> = Vec::new();
    for result in writer_results {
        if let Err(error) = result {
            errors.push(error);
        }
    }
    for result in reader_results {
        match result {
            Ok(loops) => assert!(loops >= 5, "reader must complete concurrent reads"),
            Err(error) => errors.push(error),
        }
    }
    for error in &errors {
        let lower = error.to_lowercase();
        assert!(
            !lower.contains("locked") && !lower.contains("busy"),
            "SQLITE_BUSY / lock error detected under concurrency: {error}"
        );
    }
    assert!(
        errors.is_empty(),
        "concurrent writers/readers must all succeed: {errors:?}"
    );

    // 精确行数：全部通过只读池读取，确认最终提交状态可见。
    let expected = i64::try_from(WRITERS * ITERATIONS).unwrap_or(i64::MAX);
    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(database.read_pool())
        .await
        .expect("count users");
    assert_eq!(user_count, expected, "exact users row count");
    let cache_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata_cache")
        .fetch_one(database.read_pool())
        .await
        .expect("count metadata_cache");
    assert_eq!(cache_count, expected, "exact metadata_cache row count");
    let site_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sites")
        .fetch_one(database.read_pool())
        .await
        .expect("count sites");
    assert_eq!(
        site_count,
        expected + 1,
        "exact sites row count (seed + writers)"
    );
    let stat_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM site_statistics")
        .fetch_one(database.read_pool())
        .await
        .expect("count site_statistics");
    assert_eq!(stat_count, 1, "site_statistics is one row per domain");
    let stat_row =
        sqlx::query("SELECT success, fail FROM site_statistics WHERE domain = 'stats.example.com'")
            .fetch_one(database.read_pool())
            .await
            .expect("stat counters");
    let success: i64 = stat_row.try_get("success").expect("success column");
    let fail: i64 = stat_row.try_get("fail").expect("fail column");
    let expected_success = (0..WRITERS)
        .flat_map(|writer| (0..ITERATIONS).map(move |iter| (writer + iter) % 2 == 0))
        .filter(|succeeded| *succeeded)
        .count();
    assert_eq!(
        success,
        i64::try_from(expected_success).unwrap_or(i64::MAX),
        "exact site_statistics success count"
    );
    assert_eq!(
        fail,
        expected - i64::try_from(expected_success).unwrap_or(i64::MAX),
        "exact site_statistics fail count"
    );
    let audit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mcp_audit_logs")
        .fetch_one(database.read_pool())
        .await
        .expect("count mcp_audit_logs");
    assert_eq!(audit_count, expected, "exact mcp_audit_logs row count");
    let root_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM library_roots")
        .fetch_one(database.read_pool())
        .await
        .expect("count library_roots");
    assert_eq!(root_count, 1, "exact library_roots row count");
    let item_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM library_items")
        .fetch_one(database.read_pool())
        .await
        .expect("count library_items");
    assert_eq!(item_count, expected, "exact library_items row count");
    let play_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_play_states")
        .fetch_one(database.read_pool())
        .await
        .expect("count user_play_states");
    assert_eq!(play_count, expected, "exact user_play_states row count");

    database.close().await;
}

#[tokio::test]
async fn migrate_credentials_immediately_after_init_is_compatible_with_read_pool() {
    let dir = TempDir::new("migrate-compat");
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 4)
        .await
        .expect("database initializes");
    let vault = CredentialVault::generate().expect("vault generates");

    // 读池延迟建连：init 返回时尚未打开任何读连接，随后立即执行的
    // VACUUM + wal_checkpoint(TRUNCATE) 不受读连接干扰。
    assert_eq!(
        database.read_pool().size(),
        0,
        "read_pool must not open any connection before migrate_credentials"
    );
    database
        .migrate_credentials(&vault)
        .await
        .expect("migrate_credentials succeeds immediately after init");

    sqlx::query(
        "INSERT INTO system_settings (key, value) VALUES ('tmdb.base_url', '\"https://example.invalid\"')",
    )
    .execute(database.write_pool())
    .await
    .expect("write_pool insert after migration");
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.base_url'")
            .fetch_optional(database.read_pool())
            .await
            .expect("read_pool select after migration");
    assert_eq!(value.as_deref(), Some("\"https://example.invalid\""));
    assert!(
        database.read_pool().size() >= 1,
        "read_pool must open its read-only connection on demand"
    );

    let users = UserRepo::new(database.pools(), vault.clone());
    let user = users
        .create(&new_user("migrated-user"))
        .await
        .expect("user creates through DbPools");
    let loaded = users
        .get_by_name("migrated-user")
        .await
        .expect("read_pool lookup")
        .expect("user exists");
    assert_eq!(loaded.id, user.id);

    // 再次执行迁移（幂等）后读池仍可正常查询。
    database
        .migrate_credentials(&vault)
        .await
        .expect("second migrate_credentials succeeds");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(database.read_pool())
        .await
        .expect("read_pool count after second migration");
    assert_eq!(count, 1);
    database.close().await;
}

#[tokio::test]
async fn memory_database_reuses_write_pool_for_reads_and_writes() {
    let database = Database::init("sqlite::memory:", 4)
        .await
        .expect("in-memory database initializes");
    sqlx::query(
        "INSERT INTO system_settings (key, value) VALUES ('memory.key', '\"memory-value\"')",
    )
    .execute(database.write_pool())
    .await
    .expect("write_pool insert on :memory:");
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'memory.key'")
            .fetch_optional(database.read_pool())
            .await
            .expect("read_pool select on :memory:");
    assert_eq!(value.as_deref(), Some("\"memory-value\""));

    // :memory: 读池复用写池（同一底层库），因此通过 read_pool 写入也可见。
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('memory.read', '\"same-pool\"')")
        .execute(database.read_pool())
        .await
        .expect("read_pool is the shared write pool for :memory:");
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM system_settings WHERE key LIKE 'memory.%'")
            .fetch_one(database.write_pool())
            .await
            .expect("count :memory: settings");
    assert_eq!(count, 2);

    let vault = CredentialVault::generate().expect("vault generates");
    let users = UserRepo::new(database.pools(), vault);
    let user = users
        .create(&new_user("memory-user"))
        .await
        .expect("repo write on :memory:");
    let loaded = users
        .get_by_name("memory-user")
        .await
        .expect("repo read on :memory:")
        .expect("user exists");
    assert_eq!(loaded.id, user.id);
    database
        .health_check()
        .await
        .expect("health check on :memory:");
    database.close().await;
}

#[tokio::test]
async fn real_database_under_mode_memory_directory_keeps_read_pool_and_credential_migration() {
    let dir = TempDir::new("mode-memory-dir");
    let data_dir = dir.path.join("mode=memory");
    std::fs::create_dir_all(&data_dir).expect("mode=memory directory creates");
    let db_path = data_dir.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 4)
        .await
        .expect("database initializes");

    // 目录名里的 `mode=memory` 只是普通路径文本，读池必须仍是独立的只读池。
    assert_file_database_is_secure_and_read_only("mode=memory directory", &database, &db_path)
        .await;

    // 写池写入后读池可见，证明读写两池指向同一个真实文件。
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('mode.memory.probe', '1')")
        .execute(database.write_pool())
        .await
        .expect("write_pool insert");
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'mode.memory.probe'")
            .fetch_optional(database.read_pool())
            .await
            .expect("read_pool select");
    assert_eq!(value.as_deref(), Some("1"));

    // migrate_credentials 必须把 pending 标记解析到真实 DB 所在目录并完成回填。
    let vault = CredentialVault::generate().expect("vault generates");
    let plaintext = "mode-memory-directory-plaintext";
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('custom.secret', ?)")
        .bind(serde_json::json!(plaintext).to_string())
        .execute(database.write_pool())
        .await
        .expect("plaintext setting inserted");
    let pending = data_dir.join(".credential_backfill_pending");
    std::fs::write(&pending, b"pending\n").expect("pending marker written");
    database
        .migrate_credentials(&vault)
        .await
        .expect("migrate_credentials succeeds for a mode=memory directory");
    assert!(
        !pending.exists(),
        "pending marker must be resolved under the real database directory and removed"
    );
    let raw: String =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'custom.secret'")
            .fetch_one(database.read_pool())
            .await
            .expect("encrypted setting readable through read_pool");
    assert!(
        raw.starts_with("enc:v1:"),
        "setting must be encrypted: {raw}"
    );
    assert_eq!(
        vault
            .decrypt_field("system_settings", "value", "custom.secret", &raw)
            .expect("encrypted setting decrypts"),
        serde_json::json!(plaintext).to_string()
    );
    database.close().await;
}

#[tokio::test]
async fn temporary_and_percent_encoded_memory_databases_reuse_write_pool() {
    let cwd_before = cwd_entries();
    for (label, url) in [
        ("sqlite-memory", "sqlite::memory:"),
        ("mode-memory", "sqlite://ignored?mode=memory"),
        ("percent-encoded-memory", "sqlite://ignored?mode=mem%6Fry"),
    ] {
        let database = Database::init(url, 4)
            .await
            .unwrap_or_else(|error| panic!("{label}: database initializes: {error}"));

        // PRAGMA database_list 必须确认 main 没有磁盘文件。
        let main_file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(database.write_pool())
                .await
                .unwrap_or_else(|error| panic!("{label}: database_list: {error}"));
        assert!(
            main_file.is_empty(),
            "{label}: in-memory database must not report a file path, got {main_file:?}"
        );

        // 读写都走写池：写池写入后读池必须看到同一份数据（独立只读连接会打开
        // 另一个空临时库并报 no such table）。
        sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES ('memory.reuse', '\"same-db\"')",
        )
        .execute(database.write_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: write_pool insert: {error}"));
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'memory.reuse'")
                .fetch_optional(database.read_pool())
                .await
                .unwrap_or_else(|error| panic!("{label}: read_pool select: {error}"));
        assert_eq!(
            value.as_deref(),
            Some("\"same-db\""),
            "{label}: read_pool must see write_pool data"
        );

        // 读池复用写池，因此通过 read_pool 写入也应成功并可见。
        sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES ('memory.shared', '\"shared-pool\"')",
        )
        .execute(database.read_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: read_pool must be the write pool: {error}"));
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM system_settings WHERE key LIKE 'memory.%'")
                .fetch_one(database.write_pool())
                .await
                .expect("count memory settings");
        assert_eq!(count, 2, "{label}: both rows visible on the shared pool");

        // 迁移在内存库上同样可用，且不产生任何磁盘 pending 标记。
        let vault = CredentialVault::generate().expect("vault generates");
        database
            .migrate_credentials(&vault)
            .await
            .unwrap_or_else(|error| panic!("{label}: migrate_credentials: {error}"));
        database.health_check().await.expect("health check");
        database.close().await;
    }
    assert_no_new_cwd_entries("memory URLs", &cwd_before);
}

#[tokio::test]
async fn file_uri_database_paths_are_rejected_without_creating_files() {
    let dir = TempDir::new("file-uri-reject");
    let absolute_uri_db = dir.path.join("uri_test.db");
    let absolute_encoded_db = dir.path.join("real.db");
    let embedded_query_db = dir.path.join("embedded_query.db");
    let embedded_fragment_db = dir.path.join("embedded_fragment.db");
    let embedded_nul_db = dir.path.join("embedded_nul.db");
    let cwd_before = cwd_entries();

    for (label, url) in [
        ("empty-file-uri", "sqlite://file:".to_owned()),
        ("empty-file-uri-rwc", "sqlite://file:?mode=rwc".to_owned()),
        (
            "absolute-file-uri",
            format!("sqlite://file:{}?mode=rwc", absolute_uri_db.display()),
        ),
        (
            "percent-encoded-query-memory",
            format!(
                "sqlite://file:{}%3Fmode=rwc?mode=memory",
                absolute_encoded_db.display()
            ),
        ),
        (
            "synthetic-in-memory-filename",
            "sqlite://file:sqlx-in-memory-probe.db?mode=rwc".to_owned(),
        ),
        (
            "vfs-file-uri",
            "sqlite://file:target.db?mode=rwc&vfs=unix".to_owned(),
        ),
        (
            "percent-encoded-file-scheme",
            format!("sqlite://%66ile:{}?mode=rwc", absolute_uri_db.display()),
        ),
        (
            "uppercase-file-scheme",
            format!("sqlite://FILE:{}?mode=rwc", absolute_uri_db.display()),
        ),
        (
            "embedded-query",
            format!("sqlite://{}%3Fmode=rwc", embedded_query_db.display()),
        ),
        (
            "embedded-fragment",
            format!("sqlite://{}%23fragment", embedded_fragment_db.display()),
        ),
        (
            "embedded-nul",
            format!("sqlite://{}%00suffix", embedded_nul_db.display()),
        ),
    ] {
        let error = Database::init(&url, 2)
            .await
            .expect_err(&format!("{label}: URL must be rejected"));
        assert!(
            matches!(error, StorageError::InvalidData(_)),
            "{label}: expected StorageError::InvalidData, got {error:?}"
        );
    }

    // 拒绝必须发生在打开 SQLite 之前：临时目录与 cwd 均不得出现任何文件。
    let created_in_temp: Vec<PathBuf> = std::fs::read_dir(&dir.path)
        .expect("read temp dir")
        .map(|entry| entry.expect("temp entry").path())
        .collect();
    assert!(
        created_in_temp.is_empty(),
        "rejected file: URIs must not create files in {}: {created_in_temp:?}",
        dir.path.display()
    );
    assert_path_absent("rejected file: URIs", &absolute_uri_db);
    assert_path_absent("rejected file: URIs", &absolute_encoded_db);
    assert_path_absent("rejected file: URIs", &embedded_query_db);
    assert_path_absent("rejected file: URIs", &embedded_fragment_db);
    assert_path_absent("rejected file: URIs", &embedded_nul_db);
    assert_no_new_cwd_entries("rejected file: URIs", &cwd_before);
}

#[tokio::test]
async fn normal_file_database_url_mode_rwc_keeps_secure_read_only_file_pool() {
    let dir = TempDir::new("normal-rwc");
    let db_path = dir.path.join("normal.db");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    assert_real_file_database("mode=rwc", &url, &db_path).await;
}

#[cfg(unix)]
#[tokio::test]
async fn normal_file_database_url_vfs_unix_keeps_secure_read_only_file_pool() {
    let dir = TempDir::new("normal-vfs");
    let db_path = dir.path.join("normal.db");
    let url = format!("sqlite://{}?vfs=unix", db_path.display());
    assert_real_file_database("vfs=unix", &url, &db_path).await;
}

#[tokio::test]
async fn concurrent_builtin_module_updates_preserve_disjoint_fields() {
    let (database, vault, _dir) = init_file_db("rmw-builtin", 4).await;
    let repo = BuiltinModuleRepo::new(database.pools(), vault);
    repo.ensure_defaults().await.expect("defaults");
    let before = repo
        .get_by_id("subtitle_fetch")
        .await
        .expect("get module")
        .expect("module present");
    assert!(!before.enabled);

    let blocker = block_write_pool(&database).await;
    let enabled_task = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.update(
                "subtitle_fetch",
                &BuiltinModulePatch {
                    enabled: Some(true),
                    ..BuiltinModulePatch::default()
                },
            )
            .await
        })
    };
    let interval_task = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.update(
                "subtitle_fetch",
                &BuiltinModulePatch {
                    interval_secs: Some(1_234),
                    ..BuiltinModulePatch::default()
                },
            )
            .await
        })
    };
    wait_for_blocked_writers().await;
    release_blocker(blocker).await;
    let enabled_result = enabled_task
        .await
        .expect("enabled task joins")
        .expect("enabled update succeeds");
    let interval_result = interval_task
        .await
        .expect("interval task joins")
        .expect("interval update succeeds");
    assert!(enabled_result.is_some());
    assert!(interval_result.is_some());

    let merged = repo
        .get_by_id("subtitle_fetch")
        .await
        .expect("get module")
        .expect("module present");
    assert!(
        merged.enabled,
        "enabled=true must survive the concurrent interval update"
    );
    assert_eq!(
        merged.interval_secs, 1_234,
        "interval_secs=1234 must survive the concurrent enabled update"
    );
    database.close().await;
}

#[tokio::test]
async fn concurrent_notification_channel_updates_preserve_disjoint_fields() {
    let (database, vault, _dir) = init_file_db("rmw-notification", 4).await;
    let repo = NotificationChannelRepo::new(database.pools(), vault);
    let created = repo
        .create(&NewNotificationChannel {
            name: "ops".to_owned(),
            kind: NotificationKind::Webhook,
            config: serde_json::json!({"url": "https://example.com/hook", "secret": "top-secret"}),
            events: vec!["transfer_completed".to_owned()],
            enabled: true,
        })
        .await
        .expect("channel creates");

    let blocker = block_write_pool(&database).await;
    let config_task = {
        let repo = repo.clone();
        let id = created.id;
        tokio::spawn(async move {
            repo.update(
                id,
                &NotificationChannelPatch {
                    config: Some(serde_json::json!({"url": "https://example.com/hook2"})),
                    ..NotificationChannelPatch::default()
                },
            )
            .await
        })
    };
    let enabled_task = {
        let repo = repo.clone();
        let id = created.id;
        tokio::spawn(async move {
            repo.update(
                id,
                &NotificationChannelPatch {
                    enabled: Some(false),
                    ..NotificationChannelPatch::default()
                },
            )
            .await
        })
    };
    wait_for_blocked_writers().await;
    release_blocker(blocker).await;
    let config_result = config_task
        .await
        .expect("config task joins")
        .expect("config update succeeds");
    let enabled_result = enabled_task
        .await
        .expect("enabled task joins")
        .expect("enabled update succeeds");
    assert!(config_result.is_some());
    assert!(enabled_result.is_some());

    let merged = repo
        .get_by_id(created.id)
        .await
        .expect("get channel")
        .expect("channel present");
    assert!(
        !merged.enabled,
        "enabled=false must survive the concurrent config update"
    );
    assert_eq!(
        merged.config,
        serde_json::json!({"url": "https://example.com/hook2"}),
        "config update must survive the concurrent enabled update"
    );
    assert_eq!(merged.events, vec!["transfer_completed".to_owned()]);
    assert_eq!(merged.name, "ops");
    database.close().await;
}

#[tokio::test]
async fn concurrent_webhook_updates_preserve_disjoint_fields() {
    let (database, vault, _dir) = init_file_db("rmw-webhook", 4).await;
    let repo = WebhookRepo::new(database.pools(), vault);
    let created = repo
        .create(&NewWebhook {
            name: "ops".to_owned(),
            url: "https://example.com/hook".to_owned(),
            secret: Some("signing-secret".to_owned()),
            events: vec!["transfer_completed".to_owned()],
            enabled: true,
            timeout_secs: 10,
        })
        .await
        .expect("webhook creates");

    let blocker = block_write_pool(&database).await;
    let timeout_task = {
        let repo = repo.clone();
        let id = created.id;
        tokio::spawn(async move {
            repo.update(
                id,
                &WebhookPatch {
                    timeout_secs: Some(17),
                    ..WebhookPatch::default()
                },
            )
            .await
        })
    };
    let enabled_task = {
        let repo = repo.clone();
        let id = created.id;
        tokio::spawn(async move {
            repo.update(
                id,
                &WebhookPatch {
                    enabled: Some(false),
                    ..WebhookPatch::default()
                },
            )
            .await
        })
    };
    wait_for_blocked_writers().await;
    release_blocker(blocker).await;
    let timeout_result = timeout_task
        .await
        .expect("timeout task joins")
        .expect("timeout update succeeds");
    let enabled_result = enabled_task
        .await
        .expect("enabled task joins")
        .expect("enabled update succeeds");
    assert!(timeout_result.is_some());
    assert!(enabled_result.is_some());

    let merged = repo
        .get_by_id(created.id)
        .await
        .expect("get webhook")
        .expect("webhook present");
    assert!(
        !merged.enabled,
        "enabled=false must survive the concurrent timeout update"
    );
    assert_eq!(
        merged.timeout_secs, 17,
        "timeout_secs=17 must survive the concurrent enabled update"
    );
    assert_eq!(merged.secret.as_deref(), Some("signing-secret"));
    assert_eq!(merged.url, "https://example.com/hook");
    assert_eq!(merged.events, vec!["transfer_completed".to_owned()]);
    database.close().await;
}

#[tokio::test]
async fn concurrent_library_marker_updates_keep_updated_at_monotonic() {
    const UPDATES: usize = 4;
    let (database, _vault, _dir) = init_file_db("rmw-markers", 4).await;
    let library = LibraryRepo::new(database.pools());
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Marker Root".to_owned(),
            kind: LibraryRootKind::Movies,
            path: "/markers".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root creates");
    let item = library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Marker Item",
            "/markers/item.mkv",
        ))
        .await
        .expect("item creates");

    // 把 updated_at 预置到未来，使每次更新的 `updated_at` 只取决于事务内读到的
    // 前一版本（`existing.updated_at + 1`），从而可精确断言串行化推进。
    let future = unix_now() + 10_000;
    sqlx::query("UPDATE library_items SET updated_at = ? WHERE id = ?")
        .bind(future)
        .bind(item.id)
        .execute(database.write_pool())
        .await
        .expect("seed future updated_at");

    let blocker = block_write_pool(&database).await;
    let mut handles = Vec::with_capacity(UPDATES);
    for index in 0..UPDATES {
        let library = library.clone();
        let item_id = item.id;
        handles.push(tokio::spawn(async move {
            let markers = Markers {
                intro_start_ms: Some(1_000 + index as u64),
                intro_end_ms: Some(2_000 + index as u64),
                credits_start_ms: Some(3_000 + index as u64),
            };
            library
                .update_markers(item_id, &markers)
                .await
                .map(|item| (markers, item.expect("item present")))
        }));
    }
    wait_for_blocked_writers().await;
    release_blocker(blocker).await;
    for handle in handles {
        let (markers, item) = handle
            .await
            .expect("marker task joins")
            .expect("marker update succeeds");
        assert!(item.markers_locked);
        assert_eq!(item.markers, markers);
    }

    let final_item = library
        .get_item(item.id)
        .await
        .expect("get item")
        .expect("item present");
    assert_eq!(
        final_item.updated_at,
        future + i64::try_from(UPDATES).unwrap_or(i64::MAX),
        "each serialized update_markers must advance updated_at by one"
    );
    assert!(final_item.markers_locked);
    let allowed: Vec<Markers> = (0..UPDATES)
        .map(|index| Markers {
            intro_start_ms: Some(1_000 + index as u64),
            intro_end_ms: Some(2_000 + index as u64),
            credits_start_ms: Some(3_000 + index as u64),
        })
        .collect();
    assert!(
        allowed.contains(&final_item.markers),
        "final markers must be one complete update, got {:?}",
        final_item.markers
    );
    database.close().await;
}
