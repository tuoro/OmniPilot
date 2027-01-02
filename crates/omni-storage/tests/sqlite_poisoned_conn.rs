//! SQLite 自回滚（`SQLITE_FULL` 等）后连接池自动丢弃中毒连接并恢复的回归测试。
//!
//! 覆盖：文件库与内存库确定性触发 `SQLITE_FULL` 后自动恢复、内存库锚点保活与
//! URL 隔离、`cache=private` 拒绝、健康连接不误丢（屏障顺序）、读池
//! `before_acquire` 兜底与 `UserRepo::list` 正常查询。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use omni_storage::{CredentialVault, Database, NewUser, StorageError, UserRepo};
use sqlx::sqlite::SqliteTransactionManager;
use sqlx::{Connection as _, TransactionManager};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-sqlite-poison-{}-{label}-{id}",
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

fn assert_sqlite_full(error: &sqlx::Error, label: &str) {
    match error {
        sqlx::Error::Database(database_error) => {
            assert_eq!(
                database_error.code().as_deref(),
                Some("13"),
                "{label}: expected SQLITE_FULL (13), got {error}"
            );
        }
        other => panic!("{label}: expected SQLITE_FULL database error, got {other:?}"),
    }
}

/// 用 `PRAGMA max_page_count = page_count + 1` 把写连接限制到只剩一页增长空间，
/// 在 `BEGIN IMMEDIATE` 中先写小标记行，再用大 `zeroblob` 确定性触发
/// `SQLITE_FULL`，并验证 SQLite 已自动回滚事务（标记行不存在）。
async fn poison_with_sqlite_full(database: &Database, label: &str) {
    let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(database.write_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: page_count: {error}"));
    let max_page_count = page_count + 1;
    sqlx::query(&format!("PRAGMA max_page_count = {max_page_count}"))
        .execute(database.write_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: set max_page_count: {error}"));

    let marker_key = format!("{label}.marker");
    let mut transaction = database
        .write_pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap_or_else(|error| panic!("{label}: begin poisoned transaction: {error}"));
    sqlx::query("INSERT INTO system_settings (key, value) VALUES (?, '1')")
        .bind(&marker_key)
        .execute(&mut *transaction)
        .await
        .unwrap_or_else(|error| panic!("{label}: marker insert should fit: {error}"));
    let error =
        sqlx::query("INSERT INTO system_settings (key, value) VALUES (?, zeroblob(10000000))")
            .bind(format!("{label}.blob"))
            .execute(&mut *transaction)
            .await
            .expect_err("large zeroblob must trigger SQLITE_FULL");
    assert_sqlite_full(&error, label);
    drop(transaction);

    let marker_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM system_settings WHERE key = ?")
            .bind(&marker_key)
            .fetch_one(database.read_pool())
            .await
            .unwrap_or_else(|error| panic!("{label}: marker count: {error}"));
    assert_eq!(
        marker_count, 0,
        "{label}: SQLITE_FULL must roll back the marker row"
    );
}

#[tokio::test]
async fn file_database_recovers_from_sqlite_full_and_reapplies_pragmas() {
    let dir = TempDir::new("file-full");
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
        .await
        .expect("database initializes");

    poison_with_sqlite_full(&database, "file.first").await;

    // 模拟磁盘仍然满：新事务必须可以开始，受限写入仍报 SQLITE_FULL，而不是
    // InvalidSavePointStatement。
    poison_with_sqlite_full(&database, "file.second").await;

    // 模拟空间释放：不设置低页上限，新写事务直接成功。
    let mut transaction = database
        .write_pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("write transaction must begin after recovery");
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('file.recovered', '1')")
        .execute(&mut *transaction)
        .await
        .expect("write must succeed after space is freed");
    transaction.commit().await.expect("commit after recovery");
    let recovered: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'file.recovered'")
            .fetch_optional(database.write_pool())
            .await
            .expect("recovered row query");
    assert_eq!(recovered.as_deref(), Some("1"));

    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(database.write_pool())
        .await
        .expect("journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
        .fetch_one(database.write_pool())
        .await
        .expect("synchronous");
    assert_eq!(synchronous, 1);
    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(database.write_pool())
        .await
        .expect("foreign_keys");
    assert_eq!(foreign_keys, 1);
    let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(database.write_pool())
        .await
        .expect("busy_timeout");
    assert_eq!(busy_timeout, 5_000);
    let secure_delete: i64 = sqlx::query_scalar("PRAGMA secure_delete")
        .fetch_one(database.write_pool())
        .await
        .expect("secure_delete");
    assert_eq!(secure_delete, 1);
    let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(database.write_pool())
        .await
        .expect("temp_store");
    assert_eq!(temp_store, 2);

    database.close().await;
}

#[tokio::test]
async fn memory_databases_keep_data_and_credentials_across_poisoned_connections() {
    for (label, url) in [
        ("literal-memory", "sqlite::memory:"),
        ("mode-memory", "sqlite://ignored?mode=memory"),
        ("empty-path-memory", "sqlite://?mode=memory"),
    ] {
        let database = Database::init(url, 4)
            .await
            .unwrap_or_else(|error| panic!("{label}: database initializes: {error}"));
        sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES ('tmdb.language', '\"kept\"')",
        )
        .execute(database.write_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: sentinel insert: {error}"));

        poison_with_sqlite_full(&database, label).await;

        let sentinel: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.language'")
                .fetch_optional(database.write_pool())
                .await
                .unwrap_or_else(|error| panic!("{label}: sentinel query: {error}"));
        assert_eq!(
            sentinel.as_deref(),
            Some("\"kept\""),
            "{label}: in-memory sentinel must survive connection discard"
        );
        sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES ('memory.recovered', '\"new\"')",
        )
        .execute(database.write_pool())
        .await
        .unwrap_or_else(|error| panic!("{label}: write after recovery: {error}"));
        let recovered: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'memory.recovered'")
                .fetch_optional(database.write_pool())
                .await
                .unwrap_or_else(|error| panic!("{label}: recovered query: {error}"));
        assert_eq!(recovered.as_deref(), Some("\"new\""));

        let vault = CredentialVault::generate().expect("vault generates");
        database
            .migrate_credentials(&vault)
            .await
            .unwrap_or_else(|error| panic!("{label}: migrate_credentials: {error}"));
        let sentinel_after_migration: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.language'")
                .fetch_optional(database.write_pool())
                .await
                .unwrap_or_else(|error| panic!("{label}: sentinel after migration: {error}"));
        assert_eq!(
            sentinel_after_migration.as_deref(),
            Some("\"kept\""),
            "{label}: VACUUM during credential migration must keep in-memory data"
        );
        // 丢弃 Database 仅保留克隆出的 DbPools 时，保活锚点仍随 DbPools 存活。
        let pools = database.pools();
        drop(database);
        let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(pools.write())
            .await
            .unwrap_or_else(|error| panic!("{label}: pools page_count: {error}"));
        sqlx::query(&format!("PRAGMA max_page_count = {}", page_count + 1))
            .execute(pools.write())
            .await
            .unwrap_or_else(|error| panic!("{label}: pools max_page_count: {error}"));
        let mut tx = pools
            .write()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .unwrap_or_else(|error| panic!("{label}: pools begin: {error}"));
        let error = sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES ('pools.blob', zeroblob(10000000))",
        )
        .execute(&mut *tx)
        .await
        .expect_err("large zeroblob via DbPools must trigger SQLITE_FULL");
        assert_sqlite_full(&error, label);
        drop(tx);
        let still_kept: Option<String> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.language'")
                .fetch_optional(pools.write())
                .await
                .unwrap_or_else(|error| {
                    panic!("{label}: sentinel after dropping Database: {error}")
                });
        assert_eq!(
            still_kept.as_deref(),
            Some("\"kept\""),
            "{label}: DbPools must keep memory anchor alive after Database is dropped"
        );
    }
}

#[tokio::test]
async fn two_mode_memory_databases_are_isolated() {
    let first = Database::init("sqlite://ignored?mode=memory", 2)
        .await
        .expect("first memory database initializes");
    let second = Database::init("sqlite://ignored?mode=memory", 2)
        .await
        .expect("second memory database initializes");

    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('isolation.first', '1')")
        .execute(first.write_pool())
        .await
        .expect("first insert");
    let leaked_to_second: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'isolation.first'")
            .fetch_optional(second.write_pool())
            .await
            .expect("second query");
    assert_eq!(
        leaked_to_second, None,
        "parallel mode=memory databases must not share data"
    );

    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('isolation.second', '2')")
        .execute(second.write_pool())
        .await
        .expect("second insert");
    let leaked_to_first: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'isolation.second'")
            .fetch_optional(first.write_pool())
            .await
            .expect("first query");
    assert_eq!(
        leaked_to_first, None,
        "parallel mode=memory databases must not share data"
    );

    first.close().await;
    second.close().await;
}

#[tokio::test]
async fn private_cache_memory_urls_are_rejected() {
    for url in [
        "sqlite://test?mode=memory&cache=private",
        "sqlite://?mode=memory&cache=private",
        "sqlite://:memory:?cache=private",
        "sqlite://?cache=private",
        "sqlite::memory:?cache=private",
        "sqlite://test?mode=memory&cache=PRIVATE",
        "sqlite://test?mode=memory&CACHE=private",
        "sqlite://test?mode=memory&cache=priv%61te",
        "sqlite://test?mode=memory&%63ache=private",
        "sqlite://test?cache=private&mode=memory",
        "sqlite://%3Amemory%3A?cache=private",
        "sqlite://:memory:?mode=ro",
        "sqlite::memory:?mode=RO",
    ] {
        let error = Database::init(url, 2).await.expect_err(&format!(
            "{url}: unsupported in-memory url must be rejected"
        ));
        assert!(
            matches!(error, StorageError::InvalidData(_)),
            "{url}: expected StorageError::InvalidData, got {error:?}"
        );
    }
    // 重复 cache 参数按 SQLx 后者覆盖前者语义，最后一个为 shared 时允许打开。
    let overridden = Database::init("sqlite://?mode=memory&cache=private&cache=shared", 2)
        .await
        .expect("last cache=shared overrides earlier cache=private");
    overridden.close().await;
}

async fn assert_write_cache_size(database: &Database, expected: i64, label: &str) {
    let mut connection = database
        .write_pool()
        .acquire()
        .await
        .unwrap_or_else(|error| panic!("{label}: acquire: {error}"));
    let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
        .fetch_one(&mut *connection)
        .await
        .unwrap_or_else(|error| panic!("{label}: cache_size: {error}"));
    drop(connection);
    assert_eq!(
        cache_size, expected,
        "{label}: healthy write connection must not be discarded"
    );
}

#[tokio::test]
async fn healthy_write_connection_survives_commit_rollback_and_savepoint() {
    let dir = TempDir::new("barrier");
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database initializes");
    {
        let mut connection = database.write_pool().acquire().await.expect("acquire");
        sqlx::query("PRAGMA cache_size = -12345")
            .execute(&mut *connection)
            .await
            .expect("set cache_size marker");
    }

    let mut transaction = database
        .write_pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("begin commit transaction");
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('barrier.commit', '1')")
        .execute(&mut *transaction)
        .await
        .expect("commit insert");
    transaction.commit().await.expect("commit");
    assert_write_cache_size(&database, -12345, "after commit").await;

    {
        let mut transaction = database
            .write_pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect("begin rollback transaction");
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('barrier.rollback', '1')")
            .execute(&mut *transaction)
            .await
            .expect("rollback insert");
    }
    let rolled_back: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM system_settings WHERE key = 'barrier.rollback'")
            .fetch_one(database.write_pool())
            .await
            .expect("rollback row count");
    assert_eq!(rolled_back, 0);
    assert_write_cache_size(&database, -12345, "after dropped rollback").await;

    let mut outer = database
        .write_pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("begin outer transaction");
    {
        let mut inner = outer.begin().await.expect("begin nested savepoint");
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('barrier.savepoint', '1')")
            .execute(&mut *inner)
            .await
            .expect("savepoint insert");
        inner.commit().await.expect("commit savepoint");
    }
    outer.commit().await.expect("commit outer");
    assert_write_cache_size(&database, -12345, "after nested savepoint").await;

    database.close().await;
}

#[tokio::test]
async fn write_pool_barrier_waits_for_pending_rollback_before_depth_check() {
    let dir = TempDir::new("barrier-order");
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database initializes");
    {
        let mut connection = database.write_pool().acquire().await.expect("acquire");
        sqlx::query("PRAGMA cache_size = -12345")
            .execute(&mut *connection)
            .await
            .expect("set cache_size marker");
    }

    let mut transaction = database
        .write_pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("begin transaction");
    sqlx::query("INSERT INTO system_settings (key, value) VALUES ('barrier.pending', '1')")
        .execute(&mut *transaction)
        .await
        .expect("insert");
    // 占住 worker 线程，使随后入队的 Rollback 尚未结算；若深度检查先于
    // `PRAGMA synchronous = NORMAL` 屏障执行，就会误丢健康连接。
    let slow_query = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 20000000) SELECT COUNT(*) FROM cnt";
    let timed_out = tokio::time::timeout(
        Duration::from_millis(5),
        sqlx::query_scalar::<_, i64>(slow_query).fetch_one(&mut *transaction),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "slow query must still be running when the transaction is dropped"
    );
    drop(transaction);

    assert_write_cache_size(&database, -12345, "after pending rollback").await;
    database.close().await;
}

#[tokio::test]
async fn read_pool_serves_user_list_and_discards_only_poisoned_connections() {
    let dir = TempDir::new("read-pool");
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database initializes");
    let vault = CredentialVault::generate().expect("vault generates");
    let users = UserRepo::new(database.pools(), vault);

    let created = users
        .create(&new_user("read-user"))
        .await
        .expect("user creates through write pool");
    let listed = users
        .list(None, None)
        .await
        .expect("UserRepo::list works on read_pool");
    assert_eq!(listed.total, 1);
    assert_eq!(listed.users.len(), 1);
    assert_eq!(listed.users[0].id, created.id);
    assert!(
        database.read_pool().size() >= 1,
        "list must use the read pool"
    );

    // 正常读连接设置标记后归还，再次获取必须仍复用同一连接。
    let mut connection = database.read_pool().acquire().await.expect("acquire read");
    sqlx::query("PRAGMA cache_size = -54321")
        .execute(&mut *connection)
        .await
        .expect("set read cache_size marker");
    drop(connection);
    let mut connection = database.read_pool().acquire().await.expect("acquire read");
    let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
        .fetch_one(&mut *connection)
        .await
        .expect("read cache_size");
    assert_eq!(
        cache_size, -54321,
        "healthy read connection must be reused, not discarded"
    );

    // 直接驱动事务管理器让 sqlx 深度 +1，再用裸 ROLLBACK 结束 SQLite 事务，
    // 制造“深度残留但连接仍可用”的中毒读连接。
    <SqliteTransactionManager as TransactionManager>::begin(&mut connection, Some("BEGIN".into()))
        .await
        .expect("begin tracked transaction");
    sqlx::query("ROLLBACK")
        .execute(&mut *connection)
        .await
        .expect("raw rollback");
    drop(connection);

    let mut connection = database.read_pool().acquire().await.expect("acquire read");
    let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
        .fetch_one(&mut *connection)
        .await
        .expect("read cache_size after poison");
    assert_ne!(
        cache_size, -54321,
        "poisoned read connection must be discarded by before_acquire"
    );
    drop(connection);

    let listed = users.list(None, None).await.expect("list after discard");
    assert_eq!(listed.total, 1);
    database.close().await;
}
