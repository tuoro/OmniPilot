//! SQLite WAL 读/写连接池分离集成测试。
//!
//! 覆盖：只读池写入拒绝、写事务期间读池非阻塞快照读、16 写 + 8 读高并发
//! 零 `SQLITE_BUSY`/死锁压测、`migrate_credentials` 与读池启动兼容、以及
//! `:memory:` 库复用写池的读写回退。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use omni_storage::{
    CredentialVault, Database, LibraryItemFilter, LibraryItemType, LibraryRepo, LibraryRootKind,
    McpAuditRepo, MetadataCacheRepo, NewLibraryItem, NewLibraryRoot, NewMcpAuditLog, NewSite,
    NewUser, PlayStateRepo, SiteRepo, SiteStatisticRepo, UserRepo,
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
                        i64::try_from(iter + 1).unwrap_or(1) * 1_000,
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
