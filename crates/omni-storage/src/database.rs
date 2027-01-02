use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use sqlx::Row as _;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous, SqliteTransactionManager,
};

use crate::error::StorageError;
use crate::library::{LibraryItemType, normalized_columns_from_fields};
use crate::vault::CredentialVault;

const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
const READ_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);
const RESIDUAL_TX_WARN_INTERVAL_SECS: i64 = 60;

static LAST_RESIDUAL_TX_WARN_UNIX: AtomicI64 = AtomicI64::new(0);

/// sqlx 不会在 SQLite 自回滚（`SQLITE_FULL`/`IOERR`/`NOMEM`/`BUSY` 等）后归零
/// `transaction_depth`；深度非零的连接继续使用会永久报 `InvalidSavePointStatement`。
/// 返回 `true` 时调用方应让连接池关闭并丢弃该连接。
fn connection_has_residual_transaction(conn: &SqliteConnection) -> bool {
    let depth = <SqliteTransactionManager as sqlx::TransactionManager>::get_transaction_depth(conn);
    if depth == 0 {
        return false;
    }
    let now = crate::clock::unix_now();
    let last = LAST_RESIDUAL_TX_WARN_UNIX.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= RESIDUAL_TX_WARN_INTERVAL_SECS
        && LAST_RESIDUAL_TX_WARN_UNIX
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            transaction_depth = depth,
            "discarding SQLite connection with residual transaction depth"
        );
    } else {
        tracing::debug!(
            transaction_depth = depth,
            "discarding SQLite connection with residual transaction depth"
        );
    }
    true
}

fn sqlite_connect_options(database_url: &str) -> Result<SqliteConnectOptions, StorageError> {
    Ok(SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .pragma("secure_delete", "ON")
        .pragma("temp_store", "MEMORY"))
}

/// SQLite 读/写连接池对。
///
/// 写入统一经过单连接 FIFO `write` 池（WAL 下同一时刻只有一个写事务，避免
/// `BEGIN DEFERRED` 锁升级死锁）；纯读查询走多连接只读 `read` 池，写事务进行
/// 期间仍可并行读取提交前快照。单池构造通过 `From<SqlitePool>` 兼容既有测试。
#[derive(Debug, Clone)]
pub struct DbPools {
    write: SqlitePool,
    read: SqlitePool,
    memory_anchor: Option<SqlitePool>,
}

impl DbPools {
    /// 由写池与读池构造。
    #[must_use]
    pub fn new(write: SqlitePool, read: SqlitePool) -> Self {
        Self {
            write,
            read,
            memory_anchor: None,
        }
    }

    fn with_memory_anchor(
        write: SqlitePool,
        read: SqlitePool,
        memory_anchor: Option<SqlitePool>,
    ) -> Self {
        Self {
            write,
            read,
            memory_anchor,
        }
    }

    async fn close(&self) {
        self.write.close().await;
        self.read.close().await;
        if let Some(anchor) = &self.memory_anchor {
            anchor.close().await;
        }
    }

    /// 返回写连接池（单连接 FIFO）。
    #[must_use]
    pub fn write(&self) -> &SqlitePool {
        &self.write
    }

    /// 返回读连接池（只读多连接）。
    #[must_use]
    pub fn read(&self) -> &SqlitePool {
        &self.read
    }
}

impl From<SqlitePool> for DbPools {
    fn from(pool: SqlitePool) -> Self {
        Self::new(pool.clone(), pool)
    }
}

/// SQLite 连接池与迁移入口。
#[derive(Debug, Clone)]
pub struct Database {
    pools: DbPools,
    database_path: Option<PathBuf>,
    credential_backfill_allowance: Arc<AtomicBool>,
}

impl Database {
    /// 打开数据库、执行标准 SQLx 迁移并收紧数据库文件权限。
    ///
    /// `max_read_connections` 只控制只读读池并发（至少 1）；写池始终为单连接
    /// FIFO（`max_connections(1)`），以 15 秒获取超时吸收突发写入排队。每个写
    /// 连接自动设置 WAL、`synchronous = NORMAL`、外键约束、5 秒 `busy_timeout`、
    /// `secure_delete = ON` 与 `temp_store = MEMORY`。文件型数据库的读池以
    /// `read_only(true)` + `query_only = ON` 延迟建连，不执行任何写 PRAGMA；内存库
    /// 读池复用写池（独立只读连接会打开另一个空库），并额外持有 1 个保活连接；
    /// 显式 `cache=private` 的内存 URL 会被拒绝。Unix 下将数据库及其
    /// `-wal`、`-shm` 文件权限收紧为 `0600`。`file:` URI 路径（原始或百分号
    /// 解码后）在打开数据库前直接返回 [`StorageError::InvalidData`]，仅支持
    /// `sqlite://<path>`、`sqlite::memory:` 与精确的 `mode=memory`；打开写池后
    /// 还会用 `PRAGMA database_list` 核对内存/文件判定，判定不一致同样拒绝启动。
    pub async fn init(database_url: &str, max_read_connections: u32) -> Result<Self, StorageError> {
        reject_private_memory_cache(database_url)?;
        let mut options = sqlite_connect_options(database_url)?;
        let filename = options.get_filename().to_path_buf();
        // 内存/临时库没有磁盘路径，读池复用写池；其余仅接受真实本地文件路径，
        // 后续的符号链接拒绝、0600 权限收紧与凭据迁移 pending 标记都针对该路径。
        let location = resolve_database_location(database_url, &filename)?;
        if matches!(location, DatabaseLocation::Memory) {
            // 统一归一化为共享缓存、进程内唯一命名的内存库；写池与保活锚点共用
            // 同一份选项（同一个 file:sqlx-in-memory-<seq>），彼此隔离。
            options = sqlite_connect_options("sqlite::memory:")?;
        }
        let database_path = match &location {
            DatabaseLocation::Memory => None,
            DatabaseLocation::File(path) => Some(path.clone()),
        };
        if let Some(path) = database_path.as_deref() {
            reject_sqlite_symlinks(path)?;
        }

        let memory_anchor = if database_path.is_none() {
            Some(
                SqlitePoolOptions::new()
                    .max_connections(1)
                    .min_connections(1)
                    .max_lifetime(None)
                    .idle_timeout(None)
                    .acquire_timeout(WRITE_ACQUIRE_TIMEOUT)
                    .connect_with(options.clone())
                    .await?,
            )
        } else {
            None
        };
        let write_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(WRITE_ACQUIRE_TIMEOUT)
            // 播放限速记账时会临时提到 FULL；归还时恢复，免得后面的普通写跟着变慢。
            // 该 PRAGMA 同时是 worker 队列屏障：Transaction::drop 异步入队的
            // Rollback 先被结算，再读取深度，避免误丢正常回滚后的健康连接。
            .after_release(|conn, _| {
                Box::pin(async move {
                    sqlx::query("PRAGMA synchronous = NORMAL")
                        .execute(&mut *conn)
                        .await?;
                    Ok(!connection_has_residual_transaction(conn))
                })
            })
            .connect_with(options)
            .await?;
        if let Err(error) = verify_sqlite_database_location(&write_pool, &location).await {
            write_pool.close().await;
            if let Some(anchor) = &memory_anchor {
                anchor.close().await;
            }
            return Err(error);
        }

        let mut database = Self {
            pools: DbPools::with_memory_anchor(
                write_pool.clone(),
                write_pool.clone(),
                memory_anchor,
            ),
            database_path,
            credential_backfill_allowance: Arc::new(AtomicBool::new(false)),
        };
        let just_applied_0004 = database.run_migrations().await?;
        database.backfill_library_normalized_columns().await?;
        database
            .credential_backfill_allowance
            .store(just_applied_0004, Ordering::SeqCst);
        if let Some(path) = database.database_path.as_deref() {
            tighten_sqlite_permissions(path)?;
        }

        // 迁移与权限收紧完成后再打开读池；connect_lazy_with + min_connections(0)
        // 保证此时不建立任何读连接，随后的 migrate_credentials 可独占执行
        // VACUUM + TRUNCATE checkpoint；首个只读查询到来时才按需打开连接。
        if database.database_path.is_some() {
            let read_options = SqliteConnectOptions::from_str(database_url)?
                .read_only(true)
                .create_if_missing(false)
                .foreign_keys(true)
                .busy_timeout(BUSY_TIMEOUT)
                .pragma("query_only", "ON")
                .pragma("temp_store", "MEMORY");
            let read_pool = SqlitePoolOptions::new()
                .max_connections(max_read_connections.max(1))
                .min_connections(0)
                .acquire_timeout(READ_ACQUIRE_TIMEOUT)
                .test_before_acquire(true)
                .before_acquire(|conn, _| {
                    Box::pin(async move { Ok(!connection_has_residual_transaction(conn)) })
                })
                .connect_lazy_with(read_options);
            database.pools = DbPools::new(write_pool, read_pool);
        }
        Ok(database)
    }

    /// 返回写连接池，供仓储实现与集成测试使用（向后兼容旧 `pool()`）。
    ///
    /// 内存库若需在 `Database` 释放后继续保活，应使用 [`Self::pools`] 返回的 [`DbPools`]。
    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        self.pools.write()
    }

    /// 返回写连接池（单连接 FIFO）；内存库跨生命周期保活请优先使用 [`Self::pools`]。
    #[must_use]
    pub fn write_pool(&self) -> &SqlitePool {
        self.pools.write()
    }

    /// 返回读连接池（只读多连接；内存库与写池相同）；内存库跨生命周期保活请优先使用 [`Self::pools`]。
    #[must_use]
    pub fn read_pool(&self) -> &SqlitePool {
        self.pools.read()
    }

    /// 返回可克隆的读/写连接池对，用于注入各仓储。
    #[must_use]
    pub fn pools(&self) -> DbPools {
        self.pools.clone()
    }

    /// 执行 SQLite 连通性检查（`SELECT 1`，走只读读池，不阻塞在写队列之后）。
    pub async fn health_check(&self) -> Result<(), StorageError> {
        let _: i64 = sqlx::query_scalar("SELECT 1")
            .fetch_one(self.pools.read())
            .await?;
        Ok(())
    }

    /// 回填旧明文/旧 AAD 凭据并清理旧页与 WAL；幂等，可在每次启动时调用。
    pub async fn migrate_credentials(&self, vault: &CredentialVault) -> Result<(), StorageError> {
        crate::credential_migration::run(
            self.pools.write(),
            vault,
            self.database_path.as_deref(),
            self.credential_backfill_allowance.as_ref(),
        )
        .await
    }

    /// 关闭连接池并等待所有连接释放。
    pub async fn close(&self) {
        self.pools.close().await;
    }

    /// 0011 → 0012 升级后回填 `library_items` 的五个 Rust 归一化列。
    ///
    /// 空库/已回填库只执行一次 `WHERE artist_id = ''` 的索引探测（O(1) 无写入）；
    /// 存在待回填行时在单个 `BEGIN IMMEDIATE` 事务内分批读取并更新，幂等可重入。
    async fn backfill_library_normalized_columns(&self) -> Result<(), StorageError> {
        const BACKFILL_BATCH: i64 = 500;
        let pending_id: Option<i64> =
            sqlx::query_scalar("SELECT id FROM library_items WHERE artist_id = '' LIMIT 1")
                .fetch_optional(self.pools.write())
                .await?;
        if pending_id.is_none() {
            return Ok(());
        }
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        loop {
            let rows = sqlx::query(
                "SELECT id, item_type, title, artist, album_artist, genre \
                 FROM library_items WHERE artist_id = '' ORDER BY id LIMIT ?",
            )
            .bind(BACKFILL_BATCH)
            .fetch_all(&mut *tx)
            .await?;
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                let id: i64 = row.try_get("id")?;
                let item_type_raw: String = row.try_get("item_type")?;
                let item_type = LibraryItemType::parse(&item_type_raw).ok_or_else(|| {
                    StorageError::InvalidData(format!("invalid library item type: {item_type_raw}"))
                })?;
                let title: String = row.try_get("title")?;
                let artist: Option<String> = row.try_get("artist")?;
                let album_artist: Option<String> = row.try_get("album_artist")?;
                let genre: Option<String> = row.try_get("genre")?;
                let (artist_display, artist_id, title_lower, artist_lower, genres_lower) =
                    normalized_columns_from_fields(
                        item_type,
                        &title,
                        album_artist.as_deref(),
                        artist.as_deref(),
                        genre.as_deref(),
                    );
                sqlx::query(
                    "UPDATE library_items SET artist_display = ?, artist_id = ?, \
                     title_lower = ?, artist_lower = ?, genres_lower = ? WHERE id = ?",
                )
                .bind(&artist_display)
                .bind(&artist_id)
                .bind(&title_lower)
                .bind(&artist_lower)
                .bind(&genres_lower)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn run_migrations(&self) -> Result<bool, StorageError> {
        let migrator = sqlx::migrate!("./migrations");
        let pool = self.pools.write();
        let version_4_before = migration_version_applied(pool, 4).await?;
        let legacy_tables_before =
            sqlite_table_exists(pool, "user").await? || sqlite_table_exists(pool, "site").await?;
        reconcile_legacy_migration_checksums(pool, &migrator).await?;
        // 迁移（尤其 0011 的 CHECK 约束表重建）需要临时关闭外键级联；在单独借出的
        // 迁移连接上关闭，迁移事务结束后立即恢复，其他连接始终保持 foreign_keys=ON。
        {
            let mut connection = pool.acquire().await?;
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *connection)
                .await?;
            let result = migrator.run(&mut *connection).await;
            let restore = sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *connection)
                .await;
            result?;
            restore?;
            // 迁移重建表期间临时关闭了外键；恢复 ON 后立即做一次防御性完整性校验，
            // 发现孤儿引用时 fail-closed，绝不把损坏的库静默投入使用。
            let violations = sqlx::query("PRAGMA foreign_key_check")
                .fetch_all(&mut *connection)
                .await?;
            if !violations.is_empty() {
                return Err(StorageError::InvalidData(format!(
                    "foreign key check failed after migrations: {} violation(s)",
                    violations.len()
                )));
            }
        }
        let version_4_after = migration_version_applied(pool, 4).await?;
        Ok(version_4_after && (!version_4_before || legacy_tables_before))
    }
}

async fn sqlite_table_exists(pool: &SqlitePool, name: &str) -> Result<bool, StorageError> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
    )
    .bind(name)
    .fetch_one(pool)
    .await?;
    Ok(exists != 0)
}

async fn migration_version_applied(pool: &SqlitePool, version: i64) -> Result<bool, StorageError> {
    if !sqlite_table_exists(pool, "_sqlx_migrations").await? {
        return Ok(false);
    }
    let exists: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?)")
            .bind(version)
            .fetch_one(pool)
            .await?;
    Ok(exists != 0)
}

const LEGACY_CHECKSUMS: &[(i64, &[u8])] = &[
    (
        1,
        &[
            0x5f, 0x64, 0xa3, 0x29, 0x62, 0x97, 0x68, 0xaa, 0xcf, 0x7b, 0xc3, 0xea, 0x3d, 0x7d,
            0x06, 0x52, 0xbc, 0x38, 0xdc, 0xa2, 0xc8, 0xd4, 0xf2, 0x4f, 0x3d, 0x66, 0xd7, 0x4b,
            0x96, 0x4e, 0xb9, 0x38, 0x53, 0x31, 0x37, 0xdc, 0x1c, 0x6f, 0x89, 0xe9, 0x05, 0xde,
            0x6a, 0xcb, 0xea, 0x16, 0x6f, 0xc3,
        ],
    ),
    (
        3,
        &[
            0x0f, 0x29, 0xe5, 0x30, 0x4b, 0xe0, 0x23, 0x34, 0x8c, 0x6b, 0xe7, 0x7e, 0x2d, 0xf4,
            0xb9, 0xeb, 0xa3, 0x0d, 0x41, 0x4d, 0x03, 0x0a, 0x44, 0x58, 0xcb, 0xec, 0x26, 0xd6,
            0x11, 0x78, 0x47, 0x7e, 0xa6, 0x70, 0xa2, 0x15, 0x84, 0xbd, 0xc5, 0x7b, 0xab, 0xcd,
            0xf5, 0x53, 0x78, 0x45, 0x3e, 0x66,
        ],
    ),
];

/// 旧版 0001/0003 迁移仅清理过注释；升级旧库前把已应用迁移的校验和
/// 对齐到当前嵌入版本，避免 SQLx 因注释差异拒绝启动。仅当数据库中的
/// 校验和精确等于历史版本时更新，其他漂移仍然 fail-closed。
async fn reconcile_legacy_migration_checksums(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), StorageError> {
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if table_exists == 0 {
        return Ok(());
    }
    for (version, legacy) in LEGACY_CHECKSUMS {
        let Some(migration) = migrator.iter().find(|item| item.version == *version) else {
            continue;
        };
        if migration.checksum.as_ref() == *legacy {
            continue;
        }
        sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ? AND checksum = ?")
            .bind(migration.checksum.as_ref())
            .bind(version)
            .bind(*legacy)
            .execute(pool)
            .await?;
    }
    Ok(())
}

fn sqlite_sidecar_path(filename: &Path, suffix: &str) -> PathBuf {
    let mut candidate_os = filename.as_os_str().to_os_string();
    candidate_os.push(suffix);
    PathBuf::from(candidate_os)
}

/// 数据库位置解析结果。
enum DatabaseLocation {
    /// 内存或 SQLite 临时库：没有磁盘路径，读池复用写池。
    Memory,
    /// 真实本地文件路径。
    File(PathBuf),
}

/// 按 sqlx 相同规则去掉 scheme 并按首个 `?` 切分连接 URL。
fn split_sqlite_url(database_url: &str) -> (&str, Option<&str>) {
    let stripped = database_url
        .trim_start_matches("sqlite://")
        .trim_start_matches("sqlite:");
    match stripped.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (stripped, None),
    }
}

/// 连接 URL 的查询参数是否显式指定 `mode=memory`（`url::form_urlencoded`
/// 解码后精确匹配键 `mode` 与值 `memory`，值大小写不敏感）。不使用原始子串
/// 匹配，避免路径中的 `mode=memory` 误判。
fn url_requests_memory_mode(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(key, value)| key == "mode" && value.eq_ignore_ascii_case("memory"))
    })
}

/// 按 SQLx 覆盖语义取最后一个 `cache` 查询参数，判断其是否为 `private`（大小写不敏感）。
fn url_requests_private_cache(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .filter(|(key, _)| key.eq_ignore_ascii_case("cache"))
            .last()
            .is_some_and(|(_, value)| value.eq_ignore_ascii_case("private"))
    })
}

/// 按 SQLx 覆盖语义取最后一个 `mode` 查询参数，判断其是否为 `ro`（只读，大小写不敏感）。
fn url_requests_read_only_mode(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .filter(|(key, _)| key.eq_ignore_ascii_case("mode"))
            .last()
            .is_some_and(|(_, value)| value.eq_ignore_ascii_case("ro"))
    })
}

/// 私有缓存或只读模式的内存库无法在丢弃连接或迁移时正常工作，直接拒绝。
fn reject_private_memory_cache(database_url: &str) -> Result<(), StorageError> {
    let (raw_path, query) = split_sqlite_url(database_url);
    let decoded_path = percent_decode_sqlite_path(raw_path);
    let is_memory = raw_path == ":memory:"
        || decoded_path.as_slice() == b":memory:"
        || raw_path.is_empty()
        || url_requests_memory_mode(query);
    if !is_memory {
        return Ok(());
    }
    if url_requests_private_cache(query) {
        return Err(StorageError::InvalidData(
            "SQLite in-memory database with cache=private is not supported".to_owned(),
        ));
    }
    if url_requests_read_only_mode(query) {
        return Err(StorageError::InvalidData(
            "SQLite in-memory database with mode=ro is not supported".to_owned(),
        ));
    }
    Ok(())
}

/// 按 SQLite URI 规则解码路径中的 `%XX`：仅当两位都是十六进制时解码，其余
/// 字节原样保留；只用于识别 `file:` 前缀。
fn percent_decode_sqlite_path(path: &str) -> Vec<u8> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
            {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    decoded
}

/// 路径（原始或解码后）是否以 SQLite `file:` URI scheme 开头（大小写不敏感）。
fn starts_with_sqlite_file_uri(path: &[u8]) -> bool {
    path.len() >= 5 && path[..5].eq_ignore_ascii_case(b"file:")
}

/// 解析数据库位置：仅当 URL 路径字面为 `:memory:` 或空，或查询参数精确指定
/// `mode=memory` 时返回 [`DatabaseLocation::Memory`]；其余一律视为真实文件。
///
/// `file:` URI 路径（原始或百分号解码后，大小写不敏感）在内存判定前直接拒绝：
/// sqlx 会把 `file:` 文件名原样交给 SQLite 的 URI 解析器（带 `vfs=` 时还会
/// 二次包装），路径语义无法可靠对齐，因此 fail-closed。文件名内嵌 `?`/`#`/
/// NUL 同样直接拒绝。
fn resolve_database_location(
    database_url: &str,
    filename: &Path,
) -> Result<DatabaseLocation, StorageError> {
    let (raw_path, query) = split_sqlite_url(database_url);
    let reject_file_uri = || {
        StorageError::InvalidData(
            "SQLite file: URI paths are not supported; use sqlite://<path> or sqlite::memory:"
                .to_owned(),
        )
    };
    if starts_with_sqlite_file_uri(raw_path.as_bytes())
        || starts_with_sqlite_file_uri(&percent_decode_sqlite_path(raw_path))
    {
        return Err(reject_file_uri());
    }
    let filename_text = filename.to_str().ok_or_else(|| {
        StorageError::InvalidData("sqlite database path must be valid UTF-8".to_owned())
    })?;
    // sqlx 仅对字面 `:memory:` 生成内部合成名 `file:sqlx-in-memory-<seq>`，
    // 其余以 `file:` 开头的文件名都意味着 SQLite 会按 URI 解析，直接拒绝。
    if filename_text
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
        && raw_path != ":memory:"
    {
        return Err(reject_file_uri());
    }
    if filename_text.contains('?') || filename_text.contains('#') || filename_text.contains('\0') {
        return Err(StorageError::InvalidData(
            "sqlite database path must not embed '?', '#' or NUL bytes".to_owned(),
        ));
    }
    if raw_path == ":memory:" || raw_path.is_empty() || url_requests_memory_mode(query) {
        return Ok(DatabaseLocation::Memory);
    }
    Ok(DatabaseLocation::File(filename.to_path_buf()))
}

/// 防御性核对 SQLite 实际打开的 `main` 数据库：内存判定必须对应空的 `file`
/// 列，文件判定必须对应非空路径；不一致时返回 [`StorageError::InvalidData`]。
async fn verify_sqlite_database_location(
    pool: &SqlitePool,
    location: &DatabaseLocation,
) -> Result<(), StorageError> {
    let databases: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
        .fetch_all(pool)
        .await?;
    let main_file = databases
        .into_iter()
        .find(|(_, name, _)| name == "main")
        .map(|(_, _, file)| file)
        .ok_or_else(|| {
            StorageError::InvalidData(
                "SQLite PRAGMA database_list did not report a main database".to_owned(),
            )
        })?;
    match location {
        DatabaseLocation::Memory if !main_file.is_empty() => {
            Err(StorageError::InvalidData(format!(
                "SQLite opened file-backed database {main_file:?} while an in-memory database was requested"
            )))
        }
        DatabaseLocation::File(path) if main_file.is_empty() => {
            Err(StorageError::InvalidData(format!(
                "SQLite reported an in-memory main database for file path {}",
                path.display()
            )))
        }
        _ => Ok(()),
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn reject_sqlite_symlinks(filename: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::fs;

        if filename == Path::new(":memory:") || filename.as_os_str().is_empty() {
            return Ok(());
        }
        for suffix in ["", "-wal", "-shm"] {
            let candidate = sqlite_sidecar_path(filename, suffix);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(StorageError::InvalidData(format!(
                        "sqlite path {} must not be a symlink",
                        candidate.display()
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error)),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = filename;
    }
    Ok(())
}

fn tighten_sqlite_permissions(filename: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        if filename == Path::new(":memory:") || filename.as_os_str().is_empty() {
            return Ok(());
        }
        for suffix in ["", "-wal", "-shm"] {
            let candidate = sqlite_sidecar_path(filename, suffix);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(StorageError::InvalidData(format!(
                            "sqlite path {} must not be a symlink",
                            candidate.display()
                        )));
                    }
                    if metadata.file_type().is_file() {
                        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))?;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error)),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = filename;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

    use super::{Database, LEGACY_CHECKSUMS};
    use crate::test_support::temp_dir;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    fn copy_legacy_migrations(target: &Path) {
        copy_migrations_through(target, 3);
    }

    fn copy_migrations_through(target: &Path, max_version: u32) {
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        for entry in fs::read_dir(&source_dir).expect("migration directory readable") {
            let entry = entry.expect("migration entry readable");
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(version) = name
                .split('_')
                .next()
                .and_then(|value| value.parse::<u32>().ok())
            else {
                continue;
            };
            if version <= max_version {
                fs::copy(entry.path(), target.join(&name)).expect("legacy migration copied");
            }
        }
    }

    async fn legacy_pool(db_path: &Path, migrations_dir: &Path) -> sqlx::SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("legacy database connects");
        sqlx::migrate::Migrator::new(migrations_dir)
            .await
            .expect("legacy migrator loads")
            .run(&pool)
            .await
            .expect("legacy migrations apply");
        pool
    }

    fn read_sidecars(db_path: &Path) -> Vec<u8> {
        let mut bytes = fs::read(db_path).expect("database file readable");
        for suffix in ["-wal", "-shm"] {
            let mut path = db_path.as_os_str().to_os_string();
            path.push(suffix);
            let candidate = PathBuf::from(path);
            if candidate.exists() {
                bytes.extend(fs::read(candidate).expect("sidecar readable"));
            }
        }
        bytes
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    #[tokio::test]
    async fn init_applies_pragmas_and_creates_route_a_schema() {
        let dir = temp_dir("pragmas");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(database.pool())
            .await
            .expect("journal_mode");
        assert_eq!(journal_mode.to_lowercase(), "wal");
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(database.pool())
            .await
            .expect("synchronous");
        assert_eq!(synchronous, 1);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(database.pool())
            .await
            .expect("foreign_keys");
        assert_eq!(foreign_keys, 1);
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(database.pool())
            .await
            .expect("busy_timeout");
        assert_eq!(busy_timeout, 5_000);

        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN \
             ('users','system_settings','sites','site_statistics','metadata_cache','schema_meta','_sqlx_migrations') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("schema tables");
        assert_eq!(
            tables,
            [
                "_sqlx_migrations",
                "metadata_cache",
                "schema_meta",
                "site_statistics",
                "sites",
                "system_settings",
                "users"
            ]
        );
        let old_tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('user','systemconfig','site','sitestatistic')",
        )
        .fetch_all(database.pool())
        .await
        .expect("old tables query");
        assert!(old_tables.is_empty());

        let migrations: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions");
        assert_eq!(
            migrations,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );

        let user_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('users') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("users columns");
        assert_eq!(
            user_columns,
            [
                "id",
                "name",
                "email",
                "hashed_password",
                "is_active",
                "is_superuser",
                "avatar",
                "is_otp",
                "otp_secret",
                "token_version"
            ]
        );
        let site_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('sites') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("sites columns");
        assert_eq!(
            site_columns,
            [
                "id",
                "name",
                "domain",
                "url",
                "priority",
                "rss",
                "cookie",
                "ua",
                "apikey",
                "token",
                "filter",
                "note",
                "limit_interval",
                "limit_count",
                "limit_seconds",
                "timeout",
                "is_active",
                "updated_at"
            ]
        );
        let site_defaults: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT name, dflt_value FROM pragma_table_info('sites') WHERE name IN ('priority','timeout','is_active') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("site defaults");
        assert_eq!(
            site_defaults,
            [
                ("is_active".to_owned(), Some("1".to_owned())),
                ("priority".to_owned(), Some("1".to_owned())),
                ("timeout".to_owned(), Some("15".to_owned()))
            ]
        );
        let stat_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('site_statistics') ORDER BY cid",
        )
        .fetch_all(database.pool())
        .await
        .expect("stat columns");
        assert_eq!(
            stat_columns,
            [
                "id",
                "domain",
                "success",
                "fail",
                "seconds",
                "last_state",
                "updated_at",
                "note"
            ]
        );
        let cache_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('metadata_cache') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("cache columns");
        assert_eq!(
            cache_columns,
            ["cache_key", "payload", "expires_at", "updated_at"]
        );
        let settings_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('system_settings') ORDER BY cid",
        )
        .fetch_all(database.pool())
        .await
        .expect("settings columns");
        assert_eq!(settings_columns, ["key", "value"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&db_path)
                .expect("database file exists")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        database.health_check().await.expect("health check");
        database.close().await;
    }

    #[tokio::test]
    async fn sqlx_memory_url_uses_synthetic_filename_and_pragma_location_check_is_fail_closed() {
        use super::{DatabaseLocation, verify_sqlite_database_location};
        use crate::StorageError;

        // sqlx 0.8 把字面 `:memory:` 映射为共享缓存合成文件名；解析器必须允许
        // 这一种 `file:` 文件名，而不是把它当作 file: URI 拒绝。
        let memory_options: SqliteConnectOptions =
            "sqlite::memory:".parse().expect("sqlite::memory: parses");
        assert!(
            memory_options
                .get_filename()
                .to_string_lossy()
                .starts_with("file:sqlx-in-memory-"),
            "unexpected sqlx synthetic memory filename: {:?}",
            memory_options.get_filename()
        );
        let memory_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(memory_options)
            .await
            .expect("memory pool connects");
        let error = verify_sqlite_database_location(
            &memory_pool,
            &DatabaseLocation::File(PathBuf::from(":memory:")),
        )
        .await
        .expect_err("an in-memory database must not verify as a file");
        assert!(matches!(error, StorageError::InvalidData(_)));
        verify_sqlite_database_location(&memory_pool, &DatabaseLocation::Memory)
            .await
            .expect("in-memory database verifies as memory");
        memory_pool.close().await;

        let dir = temp_dir("pragma-location");
        let db_path = dir.path().join("verify.db");
        let file_options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let file_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(file_options)
            .await
            .expect("file pool connects");
        let error = verify_sqlite_database_location(&file_pool, &DatabaseLocation::Memory)
            .await
            .expect_err("a file database must not verify as memory");
        assert!(matches!(error, StorageError::InvalidData(_)));
        verify_sqlite_database_location(&file_pool, &DatabaseLocation::File(db_path.clone()))
            .await
            .expect("file database verifies as file");
        file_pool.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_database_path_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink-db");
        let target = dir.path().join("target.db");
        fs::write(&target, b"").expect("target file");
        let link = dir.path().join("link.db");
        symlink(&target, &link).expect("symlink");
        assert!(
            Database::init(&format!("sqlite://{}", link.display()), 1)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn health_check_fails_after_pool_closed() {
        let dir = temp_dir("closed");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("database initializes");
        database.close().await;
        assert!(database.health_check().await.is_err());
    }

    #[tokio::test]
    async fn upgrade_0001_to_0004_preserves_data_rekeys_credentials_and_scrubs_plaintext() {
        let dir = temp_dir("upgrade-route-a");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("upgrade-route-a-migrations");
        copy_legacy_migrations(legacy_migrations.path());

        let vault = CredentialVault::from_master_key(&[7_u8; 32]).expect("vault");
        let old_site_id = 1_i64;
        let old_rss = "https://legacy-rss.example/feed?token=rss-secret-value";
        let old_cookie = "legacy-cookie-secret-value";
        let old_apikey = "legacy-apikey-secret-value";
        let old_token = "legacy-token-secret-value";
        let old_note = "{\"schema\":\"legacy\"}";
        let legacy_secrets = [
            "legacy-api-token-value",
            "legacy-tmdb-key-value",
            "legacy-tmdb-bearer-value",
            "legacy-cookiecloud-key-value",
            "legacy-cookiecloud-password-value",
            "legacy-otp-secret-value",
            old_rss,
            old_cookie,
            old_apikey,
            old_token,
        ];

        {
            let pool = legacy_pool(&db_path, legacy_migrations.path()).await;
            let versions: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                    .fetch_all(&pool)
                    .await
                    .expect("legacy versions");
            assert_eq!(versions, [1, 2, 3]);
            for (version, legacy) in LEGACY_CHECKSUMS {
                sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                    .bind(*legacy)
                    .bind(version)
                    .execute(&pool)
                    .await
                    .expect("legacy checksum installed");
            }

            sqlx::query(
                "INSERT INTO \"user\" (name, email, account_type, hashed_password, is_active, is_superuser, is_otp, otp_secret, notification_identity) \
                 VALUES ('legacy-user', 'legacy@example.com', 'local', '$argon2id$legacy', 1, 1, 1, 'legacy-otp-secret-value', 'notify')",
            )
            .execute(&pool)
            .await
            .expect("legacy user");

            for (key, value) in [
                ("API_TOKEN", json!("legacy-api-token-value")),
                ("TMDB_API_KEY", json!("legacy-tmdb-key-value")),
                ("TMDB_API_TOKEN", json!("legacy-tmdb-bearer-value")),
                ("TMDB_API_DOMAIN", json!("https://tmdb.example")),
                ("TMDB_LANGUAGE", json!("zh-CN")),
                ("DOUBAN_ENABLED", json!(true)),
                ("COOKIECLOUD_KEY", json!("legacy-cookiecloud-key-value")),
                (
                    "COOKIECLOUD_PASSWORD",
                    json!("legacy-cookiecloud-password-value"),
                ),
                ("COOKIECLOUD_HOST", json!("https://cc.example")),
                ("custom.setting", json!({"keep": true})),
                // 新命名空间已存在时优先于旧键。
                ("tmdb.api_key", json!("new-namespace-key-value")),
            ] {
                sqlx::query("INSERT INTO systemconfig (key, value) VALUES (?, ?)")
                    .bind(key)
                    .bind(value.to_string())
                    .execute(&pool)
                    .await
                    .expect("legacy setting");
            }

            let old_rss_cipher = vault
                .encrypt_field("site", "rss", old_site_id, old_rss)
                .expect("encrypt old rss");
            let old_cookie_cipher = vault
                .encrypt_field("site", "cookie", old_site_id, old_cookie)
                .expect("encrypt old cookie");
            let old_apikey_cipher = vault
                .encrypt_field("site", "apikey", old_site_id, old_apikey)
                .expect("encrypt old apikey");
            let old_token_cipher = vault
                .encrypt_field("site", "token", old_site_id, old_token)
                .expect("encrypt old token");
            let old_note_cipher = vault
                .encrypt_field("site", "note", old_site_id, old_note)
                .expect("encrypt old note");
            sqlx::query(
                "INSERT INTO site (id, name, domain, url, pri, rss, cookie, ua, apikey, token, proxy, \"filter\", render, \"public\", note, timeout, is_active, lst_mod_date, downloader) \
                 VALUES (?, 'Legacy', 'legacy.example.com', 'https://legacy.example.com', 5, ?, ?, 'LegacyUA', ?, ?, 1, '4K', 1, 1, ?, 30, 1, '2024-01-02 03:04:05', 'qb')",
            )
            .bind(old_site_id)
            .bind(&old_rss_cipher)
            .bind(&old_cookie_cipher)
            .bind(&old_apikey_cipher)
            .bind(&old_token_cipher)
            .bind(&old_note_cipher)
            .execute(&pool)
            .await
            .expect("legacy site");

            sqlx::query(
                "INSERT INTO sitestatistic (domain, success, fail, seconds, lst_state, lst_mod_date, note) VALUES \
                 ('legacy.example.com', 3, 1, 2, 0, '2024-01-02 03:04:05', '{\"s\":1}'), \
                 ('orphan.example.com', 9, 9, 9, 1, '2024-01-02 03:04:05', NULL)",
            )
            .execute(&pool)
            .await
            .expect("legacy stats");

            sqlx::query(
                "INSERT INTO metadata_cache (cache_key, provider, payload, expires_at, updated_at) \
                 VALUES ('legacy-key', 'tmdb', '{\"ok\":true}', 4102444800, 1700000000000)",
            )
            .execute(&pool)
            .await
            .expect("legacy cache");
            pool.close().await;
        }

        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("0004 applies");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions");
        assert_eq!(
            versions,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );

        let user_row: (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT name, email, otp_secret FROM users WHERE name = 'legacy-user'")
                .fetch_one(database.pool())
                .await
                .expect("legacy user preserved");
        assert_eq!(user_row.0, "legacy-user");
        assert_eq!(user_row.1.as_deref(), Some("legacy@example.com"));
        assert_eq!(user_row.2.as_deref(), Some("legacy-otp-secret-value"));

        let settings: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("settings migrated");
        let keys: Vec<&str> = settings.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "auth.api_token",
                "cookiecloud.host",
                "cookiecloud.key",
                "cookiecloud.password",
                "custom.setting",
                "douban.enabled",
                "tmdb.api_key",
                "tmdb.base_url",
                "tmdb.bearer_token",
                "tmdb.language"
            ]
        );
        let tmdb_key = settings
            .iter()
            .find(|(key, _)| key == "tmdb.api_key")
            .and_then(|(_, value)| value.as_deref())
            .expect("new key wins");
        assert!(tmdb_key.contains("new-namespace-key-value"));
        let cookiecloud_host = settings
            .iter()
            .find(|(key, _)| key == "cookiecloud.host")
            .and_then(|(_, value)| value.clone())
            .expect("host present");
        assert_eq!(cookiecloud_host, "\"https://cc.example\"");

        let site_row: (i64, i64) =
            sqlx::query_as("SELECT priority, updated_at FROM sites WHERE id = ?")
                .bind(old_site_id)
                .fetch_one(database.pool())
                .await
                .expect("site migrated");
        assert_eq!(site_row.0, 5);
        let expected_epoch: i64 =
            sqlx::query_scalar("SELECT CAST(strftime('%s', '2024-01-02 03:04:05') AS INTEGER)")
                .fetch_one(database.pool())
                .await
                .expect("expected epoch");
        assert_eq!(site_row.1, expected_epoch);
        let stat_rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
            "SELECT domain, last_state, updated_at, success FROM site_statistics ORDER BY domain",
        )
        .fetch_all(database.pool())
        .await
        .expect("stats migrated");
        assert_eq!(stat_rows.len(), 1);
        assert_eq!(stat_rows[0].0, "legacy.example.com");
        assert_eq!(stat_rows[0].1, 0);
        assert_eq!(stat_rows[0].2, expected_epoch);
        assert_eq!(stat_rows[0].3, 3);

        let cache_row: (String, i64) = sqlx::query_as(
            "SELECT payload, updated_at FROM metadata_cache WHERE cache_key = 'legacy-key'",
        )
        .fetch_one(database.pool())
        .await
        .expect("cache migrated");
        assert_eq!(cache_row.0, "{\"ok\":true}");
        assert_eq!(cache_row.1, 1_700_000_000);

        database
            .migrate_credentials(&vault)
            .await
            .expect("credentials backfilled");

        let raw_settings: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("raw settings");
        for (key, value) in &raw_settings {
            if crate::is_sensitive_setting_key(key) {
                let raw = value.as_deref().expect("sensitive value present");
                assert!(
                    raw.starts_with(CIPHERTEXT_PREFIX),
                    "{key} must be encrypted"
                );
                for secret in legacy_secrets {
                    assert!(!raw.contains(secret), "{key} leaks {secret}");
                }
            }
        }
        let raw_otp: String =
            sqlx::query_scalar("SELECT otp_secret FROM users WHERE name = 'legacy-user'")
                .fetch_one(database.pool())
                .await
                .expect("raw otp");
        assert!(raw_otp.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw_otp.contains("legacy-otp-secret-value"));

        let raw_site: (String, String, String, String, String) =
            sqlx::query_as("SELECT rss, cookie, apikey, token, note FROM sites WHERE id = ?")
                .bind(old_site_id)
                .fetch_one(database.pool())
                .await
                .expect("raw site");
        for value in [
            &raw_site.0,
            &raw_site.1,
            &raw_site.2,
            &raw_site.3,
            &raw_site.4,
        ] {
            assert!(value.starts_with(CIPHERTEXT_PREFIX));
            for secret in legacy_secrets {
                assert!(!value.contains(secret));
            }
        }
        let site_repo = crate::SiteRepo::new(database.pool().clone(), vault.clone());
        let site = site_repo
            .get_by_id(old_site_id)
            .await
            .expect("rekeyed site decrypts")
            .expect("site exists");
        assert_eq!(site.rss.as_deref(), Some(old_rss));
        assert_eq!(site.cookie.as_deref(), Some(old_cookie));
        assert_eq!(site.apikey.as_deref(), Some(old_apikey));
        assert_eq!(site.token.as_deref(), Some(old_token));
        assert_eq!(
            site.note.as_ref().and_then(|v| v.get("schema")),
            Some(&json!("legacy"))
        );
        let settings_repo = crate::SystemSettingsRepo::new(database.pool().clone(), vault.clone());
        assert_eq!(
            settings_repo.get("auth.api_token").await.expect("setting"),
            Some(json!("legacy-api-token-value"))
        );
        assert_eq!(
            settings_repo.get("tmdb.api_key").await.expect("setting"),
            Some(json!("new-namespace-key-value"))
        );
        assert_eq!(
            settings_repo
                .get("cookiecloud.password")
                .await
                .expect("setting"),
            Some(json!("legacy-cookiecloud-password-value"))
        );
        let user_repo = crate::UserRepo::new(database.pool().clone(), vault.clone());
        let user = user_repo
            .get_by_name("legacy-user")
            .await
            .expect("user decrypts")
            .expect("user exists");
        assert_eq!(user.otp_secret.as_deref(), Some("legacy-otp-secret-value"));

        // 写入一次非敏感设置触发 WAL 帧生成，再扫描 db + wal + shm。
        settings_repo
            .set("tmdb.language", &json!("en-US"))
            .await
            .expect("write setting");
        let raw_disk = read_sidecars(&db_path);
        for secret in legacy_secrets {
            assert!(
                !contains(&raw_disk, secret),
                "plaintext credential {secret} remains in SQLite files"
            );
        }
        database.close().await;
    }

    async fn fresh_route_a_database(
        label: &str,
    ) -> (crate::test_support::TempDir, PathBuf, Database) {
        let dir = temp_dir(label);
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("fresh route A database initializes");
        (dir, db_path, database)
    }

    #[tokio::test]
    async fn credential_backfill_wrong_key_leaves_database_untouched_and_original_key_starts() {
        let (_dir, db_path, database) = fresh_route_a_database("backfill-wrong-key").await;
        let vault_a = CredentialVault::from_master_key(&[7_u8; 32]).expect("vault a");
        let vault_b = CredentialVault::from_master_key(&[8_u8; 32]).expect("vault b");
        let secret_value = json!("wrong-key-must-not-rewrite").to_string();
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('custom.secret', ?)")
            .bind(&secret_value)
            .execute(database.pool())
            .await
            .expect("plaintext setting");
        sqlx::query("INSERT INTO users (name, otp_secret) VALUES ('legacy', 'otp-plain-value')")
            .execute(database.pool())
            .await
            .expect("plaintext otp");
        let site = sqlx::query(
            "INSERT INTO sites (name, domain, url, rss, cookie, updated_at) \
             VALUES ('Legacy', 'legacy.example.com', 'https://legacy.example.com', \
                     'rss-plain-value', 'cookie-plain-value', 1)",
        )
        .execute(database.pool())
        .await
        .expect("plaintext site");
        let site_id = site.last_insert_rowid();

        database
            .migrate_credentials(&vault_a)
            .await
            .expect("initial backfill with original key");
        sqlx::query("DELETE FROM schema_meta WHERE key = 'credential_backfill_v1'")
            .execute(database.pool())
            .await
            .expect("remove marker to force preflight");

        let before_settings: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("settings before");
        let before_otp: Vec<Option<String>> =
            sqlx::query_scalar("SELECT otp_secret FROM users ORDER BY id")
                .fetch_all(database.pool())
                .await
                .expect("otp before");
        let before_site: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT rss, cookie FROM sites WHERE id = ?")
                .bind(site_id)
                .fetch_one(database.pool())
                .await
                .expect("site before");

        let wrong = database.migrate_credentials(&vault_b).await;
        assert!(
            matches!(wrong, Err(crate::StorageError::Encryption(_))),
            "wrong key must fail preflight: {wrong:?}"
        );
        let after_settings: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("settings after");
        let after_otp: Vec<Option<String>> =
            sqlx::query_scalar("SELECT otp_secret FROM users ORDER BY id")
                .fetch_all(database.pool())
                .await
                .expect("otp after");
        let after_site: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT rss, cookie FROM sites WHERE id = ?")
                .bind(site_id)
                .fetch_one(database.pool())
                .await
                .expect("site after");
        assert_eq!(after_settings, before_settings);
        assert_eq!(after_otp, before_otp);
        assert_eq!(after_site, before_site);
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'credential_backfill_v1'",
        )
        .fetch_optional(database.pool())
        .await
        .expect("marker");
        assert!(marker.is_none(), "failed preflight must not mark done");

        database
            .migrate_credentials(&vault_a)
            .await
            .expect("original key still starts");
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'credential_backfill_v1'",
        )
        .fetch_optional(database.pool())
        .await
        .expect("marker");
        assert_eq!(marker.as_deref(), Some("done"));
        let cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(site_id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        assert!(cookie.starts_with(CIPHERTEXT_PREFIX));
        assert_eq!(
            vault_a
                .decrypt_field("sites", "cookie", site_id, &cookie)
                .expect("original key decrypts"),
            "cookie-plain-value"
        );
        assert!(!contains(&read_sidecars(&db_path), "cookie-plain-value"));
        database.close().await;
    }

    #[tokio::test]
    async fn credential_backfill_without_marker_reruns_scrub_and_wal_has_no_plaintext() {
        let (_dir, db_path, database) = fresh_route_a_database("backfill-restart").await;
        let vault = CredentialVault::from_master_key(&[9_u8; 32]).expect("vault");
        let first_secret = "wal-plaintext-secret-value";
        let restart_secret = "restart-wal-plaintext-secret";
        let restart_cookie = "restart-cookie-plaintext-secret";
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('custom.secret', ?)")
            .bind(json!(first_secret).to_string())
            .execute(database.pool())
            .await
            .expect("plaintext setting");
        sqlx::query("INSERT INTO users (name, otp_secret) VALUES ('legacy', 'otp-wal-plaintext')")
            .execute(database.pool())
            .await
            .expect("plaintext otp");
        let site = sqlx::query(
            "INSERT INTO sites (name, domain, url, rss, cookie, updated_at) \
             VALUES ('Legacy', 'legacy.example.com', 'https://legacy.example.com', \
                     'rss-wal-plaintext', 'cookie-wal-plaintext', 1)",
        )
        .execute(database.pool())
        .await
        .expect("plaintext site");
        let site_id = site.last_insert_rowid();

        database
            .migrate_credentials(&vault)
            .await
            .expect("first backfill");
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'credential_backfill_v1'",
        )
        .fetch_optional(database.pool())
        .await
        .expect("marker");
        assert_eq!(marker.as_deref(), Some("done"));
        assert!(!contains(&read_sidecars(&db_path), first_secret));
        assert!(!contains(&read_sidecars(&db_path), "otp-wal-plaintext"));
        assert!(!contains(&read_sidecars(&db_path), "cookie-wal-plaintext"));

        // 模拟提交后、写 done 前崩溃：完成标记缺失但外部 pending 仍在，重启必须重新回填并 scrub。
        sqlx::query("DELETE FROM schema_meta WHERE key = 'credential_backfill_v1'")
            .execute(database.pool())
            .await
            .expect("remove marker");
        let pending = crate::credential_migration::pending_marker_path(&db_path);
        crate::credential_migration::write_pending_marker(&pending)
            .expect("write crash recovery pending marker");
        assert!(crate::credential_migration::pending_marker_exists(&pending).expect("pending"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&pending)
                .expect("pending metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "pending marker must be 0600");
        }
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('custom.restart', ?)")
            .bind(json!(restart_secret).to_string())
            .execute(database.pool())
            .await
            .expect("restart plaintext setting");
        sqlx::query("UPDATE sites SET cookie = ? WHERE id = ?")
            .bind(restart_cookie)
            .bind(site_id)
            .execute(database.pool())
            .await
            .expect("restart plaintext cookie");

        database
            .migrate_credentials(&vault)
            .await
            .expect("restart backfill");
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'credential_backfill_v1'",
        )
        .fetch_optional(database.pool())
        .await
        .expect("marker");
        assert_eq!(marker.as_deref(), Some("done"));
        assert!(
            !crate::credential_migration::pending_marker_exists(&pending).expect("pending"),
            "pending marker must be removed after successful scrub and done write"
        );
        let raw = read_sidecars(&db_path);
        for secret in [first_secret, restart_secret, restart_cookie] {
            assert!(
                !contains(&raw, secret),
                "plaintext {secret} remains after restart scrub"
            );
        }
        let raw_settings: Vec<(String, String)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("raw settings");
        for (key, value) in raw_settings {
            if crate::is_sensitive_setting_key(&key) {
                assert!(value.starts_with(CIPHERTEXT_PREFIX), "{key} not encrypted");
            }
        }
        let raw_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(site_id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        assert!(raw_cookie.starts_with(CIPHERTEXT_PREFIX));
        assert_eq!(
            vault
                .decrypt_field("sites", "cookie", site_id, &raw_cookie)
                .expect("cookie decrypts"),
            restart_cookie
        );
        database.close().await;
    }

    #[tokio::test]
    async fn completed_backfill_rejects_plaintext_or_legacy_aad_tampering() {
        let (_dir, _db_path, database) = fresh_route_a_database("backfill-tamper").await;
        let vault = CredentialVault::from_master_key(&[10_u8; 32]).expect("vault");
        let original_setting = json!("done-original-setting").to_string();
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('custom.secret', ?)")
            .bind(&original_setting)
            .execute(database.pool())
            .await
            .expect("plaintext setting");
        let site = sqlx::query(
            "INSERT INTO sites (name, domain, url, cookie, updated_at) \
             VALUES ('Legacy', 'legacy.example.com', 'https://legacy.example.com', \
                     'done-original-cookie', 1)",
        )
        .execute(database.pool())
        .await
        .expect("plaintext site");
        let site_id = site.last_insert_rowid();
        database
            .migrate_credentials(&vault)
            .await
            .expect("completed backfill");
        let encrypted_setting: String =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'custom.secret'")
                .fetch_one(database.pool())
                .await
                .expect("encrypted setting");
        let encrypted_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(site_id)
            .fetch_one(database.pool())
            .await
            .expect("encrypted cookie");

        let tampered = json!("tampered-after-done").to_string();
        sqlx::query("UPDATE system_settings SET value = ? WHERE key = 'custom.secret'")
            .bind(&tampered)
            .execute(database.pool())
            .await
            .expect("tamper setting");
        let result = database.migrate_credentials(&vault).await;
        assert!(
            matches!(result, Err(crate::StorageError::Encryption(_))),
            "plaintext after done must fail closed: {result:?}"
        );
        let raw: String =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'custom.secret'")
                .fetch_one(database.pool())
                .await
                .expect("raw setting");
        assert_eq!(
            raw, tampered,
            "fail-closed must not rewrite tampered plaintext"
        );
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'credential_backfill_v1'",
        )
        .fetch_optional(database.pool())
        .await
        .expect("marker");
        assert_eq!(marker.as_deref(), Some("done"));

        sqlx::query("UPDATE system_settings SET value = ? WHERE key = 'custom.secret'")
            .bind(&encrypted_setting)
            .execute(database.pool())
            .await
            .expect("restore setting");
        let legacy_cookie = vault
            .encrypt_field("site", "cookie", site_id, "legacy-aad-tamper")
            .expect("legacy aad ciphertext");
        sqlx::query("UPDATE sites SET cookie = ? WHERE id = ?")
            .bind(&legacy_cookie)
            .bind(site_id)
            .execute(database.pool())
            .await
            .expect("tamper site with old aad");
        let result = database.migrate_credentials(&vault).await;
        assert!(
            matches!(result, Err(crate::StorageError::Encryption(_))),
            "old AAD after done must fail closed: {result:?}"
        );
        let raw_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(site_id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        assert_eq!(raw_cookie, legacy_cookie);
        assert_ne!(raw_cookie, encrypted_cookie);
        database.close().await;
    }

    #[tokio::test]
    async fn upgrade_0015_pauses_active_tv_without_season_and_keeps_completed() {
        let dir = temp_dir("upgrade-0015-season");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("upgrade-0015-season-migrations");
        copy_migrations_through(legacy_migrations.path(), 14);
        {
            let pool = legacy_pool(&db_path, legacy_migrations.path()).await;
            sqlx::query("INSERT INTO users (id, name) VALUES (1, 'legacy')")
                .execute(&pool)
                .await
                .expect("legacy user");
            sqlx::query(
                "INSERT INTO subscriptions \
                 (user_id, title, media_type, media_source, media_id, season, status, \
                  check_interval_secs, next_check_at, created_at, updated_at) \
                 VALUES \
                 (1, 'Legacy Active', 'tv', 'tmdb', 'legacy-active', NULL, 'active', 3600, 1, 1, 1), \
                 (1, 'Legacy Done', 'tv', 'tmdb', 'legacy-done', NULL, 'completed', 3600, 1, 1, 1)",
            )
            .execute(&pool)
            .await
            .expect("legacy subscriptions");
            sqlx::query(
                "INSERT INTO subscriptions \
                 (user_id, title, media_type, media_source, media_id, season, total_episodes, \
                  downloaded_episodes_json, status, check_interval_secs, next_check_at, \
                  created_at, updated_at) \
                 VALUES \
                 (1, 'Legacy Paused', 'tv', 'tmdb', 'legacy-paused', NULL, 12, '[1,2,3]', \
                  'paused', 3600, 1, 1, 1)",
            )
            .execute(&pool)
            .await
            .expect("legacy paused subscription");
            pool.close().await;
        }
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("0015 applies");
        let active: (String, Option<String>) = sqlx::query_as(
            "SELECT status, last_error FROM subscriptions WHERE media_id = 'legacy-active'",
        )
        .fetch_one(database.pool())
        .await
        .expect("active row");
        assert_eq!(active.0, "paused");
        assert_eq!(
            active.1.as_deref(),
            Some("请填写季号（并确认已下载集数和总集数）后恢复订阅")
        );
        let completed: (String, Option<String>) = sqlx::query_as(
            "SELECT status, last_error FROM subscriptions WHERE media_id = 'legacy-done'",
        )
        .fetch_one(database.pool())
        .await
        .expect("completed row");
        assert_eq!(completed.0, "completed");
        assert_eq!(completed.1, None);

        let paused: (String, Option<String>, Option<i64>, String, Option<i64>) = sqlx::query_as(
            "SELECT status, last_error, total_episodes, downloaded_episodes_json, season \
             FROM subscriptions WHERE media_id = 'legacy-paused'",
        )
        .fetch_one(database.pool())
        .await
        .expect("paused row");
        assert_eq!(paused.0, "paused");
        assert_eq!(paused.1, None, "already paused rows keep their diagnostics");
        assert_eq!(paused.2, Some(12));
        assert_eq!(paused.3, "[1,2,3]");
        assert_eq!(paused.4, None);

        use crate::subscription::{SubscriptionPatch, SubscriptionRepo, SubscriptionStatus};
        let repo = SubscriptionRepo::new(database.pool().clone());
        let paused_id: i64 =
            sqlx::query_scalar("SELECT id FROM subscriptions WHERE media_id = 'legacy-paused'")
                .fetch_one(database.pool())
                .await
                .expect("paused id");
        let error = repo
            .resume(paused_id, Some(1))
            .await
            .expect_err("resume still requires a season");
        assert!(error.to_string().contains("必须指定季号"), "{error}");
        let missing = repo
            .update(
                paused_id,
                Some(1),
                &SubscriptionPatch {
                    season: Some(Some(1)),
                    status: Some(SubscriptionStatus::Active),
                    ..SubscriptionPatch::default()
                },
            )
            .await
            .expect_err("changing season requires submitting history and total");
        assert!(
            missing.to_string().contains("downloaded_episodes"),
            "{missing}"
        );
        let restored = repo
            .update(
                paused_id,
                Some(1),
                &SubscriptionPatch {
                    season: Some(Some(1)),
                    downloaded_episodes: Some(vec![1, 2, 3]),
                    total_episodes: Some(Some(12)),
                    status: Some(SubscriptionStatus::Active),
                    ..SubscriptionPatch::default()
                },
            )
            .await
            .expect("fill season and activate")
            .expect("paused exists");
        assert_eq!(restored.status, SubscriptionStatus::Active);
        assert_eq!(restored.season, Some(1));
        assert_eq!(restored.downloaded_episodes, vec![1, 2, 3]);
        assert_eq!(restored.total_episodes, Some(12));
        assert_eq!(restored.last_error, None);
        let due = repo
            .list_due(crate::unix_now() + 1, 64)
            .await
            .expect("due subscriptions");
        assert!(
            due.iter().any(|record| record.id == paused_id),
            "restored subscription must be schedulable"
        );
        database.close().await;
    }

    #[tokio::test]
    async fn upgrade_0004_drops_obsolete_settings_normalizes_domains_and_keeps_sequences() {
        let dir = temp_dir("upgrade-0004-minor");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("upgrade-0004-minor-migrations");
        copy_legacy_migrations(legacy_migrations.path());
        {
            let pool = legacy_pool(&db_path, legacy_migrations.path()).await;
            sqlx::query("INSERT INTO \"user\" (id, name) VALUES (7, 'legacy')")
                .execute(&pool)
                .await
                .expect("legacy user");
            sqlx::query("INSERT INTO \"user\" (id, name) VALUES (9, 'deleted-high-water')")
                .execute(&pool)
                .await
                .expect("high water user");
            sqlx::query("DELETE FROM \"user\" WHERE id = 9")
                .execute(&pool)
                .await
                .expect("delete high water user");
            for (key, value) in [
                ("BANGUMI_ACCESS_TOKEN", "\"bangumi-secret\""),
                ("BANGUMI_ENABLED", "true"),
                ("TMDB_IMAGE_DOMAIN", "\"https://image.example\""),
                ("WALLPAPER_PATH", "\"/wallpapers\""),
                ("WALLPAPER_ENABLED", "true"),
                ("bangumi.enabled", "true"),
                ("wallpaper.mode", "\"dark\""),
                ("custom.setting", "{\"keep\":true}"),
            ] {
                sqlx::query("INSERT INTO systemconfig (key, value) VALUES (?, ?)")
                    .bind(key)
                    .bind(value)
                    .execute(&pool)
                    .await
                    .expect("legacy setting");
            }
            sqlx::query(
                "INSERT INTO site (id, name, domain, url, lst_mod_date) VALUES \
                 (9, 'Kept', ' Example.COM ', 'https://example.com', '2024-01-02 03:04:05'), \
                 (10, 'Duplicate', 'example.com', 'https://example.com', '2024-01-02 03:04:05'), \
                 (11, 'DeletedHighWater', 'deleted.example.com', 'https://deleted.example.com', '2024-01-02 03:04:05')",
            )
            .execute(&pool)
            .await
            .expect("legacy sites");
            sqlx::query("DELETE FROM site WHERE id = 11")
                .execute(&pool)
                .await
                .expect("delete high water site");
            sqlx::query(
                "INSERT INTO sitestatistic (id, domain, success, fail, seconds, lst_state, lst_mod_date) VALUES \
                 (5, ' Example.COM ', 1, 0, 1, 0, '2024-01-02 03:04:05'), \
                 (6, 'example.com', 2, 0, 2, 0, '2024-01-02 03:04:05'), \
                 (9, 'deleted.example.com', 1, 0, 1, 0, '2024-01-02 03:04:05')",
            )
            .execute(&pool)
            .await
            .expect("legacy statistics");
            sqlx::query("DELETE FROM sitestatistic WHERE id = 9")
                .execute(&pool)
                .await
                .expect("delete high water statistic");
            pool.close().await;
        }
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("0004 applies");
        let settings: Vec<String> =
            sqlx::query_scalar("SELECT key FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("settings");
        assert_eq!(settings, ["custom.setting"]);
        let sites: Vec<(i64, String)> = sqlx::query_as("SELECT id, domain FROM sites ORDER BY id")
            .fetch_all(database.pool())
            .await
            .expect("sites");
        assert_eq!(sites, [(9, "example.com".to_owned())]);
        let stats: Vec<(i64, String, i64)> =
            sqlx::query_as("SELECT id, domain, success FROM site_statistics ORDER BY id")
                .fetch_all(database.pool())
                .await
                .expect("statistics");
        assert_eq!(stats, [(6, "example.com".to_owned(), 2)]);

        let user_seq: i64 =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'users'")
                .fetch_one(database.pool())
                .await
                .expect("users sequence");
        let site_seq: i64 =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'sites'")
                .fetch_one(database.pool())
                .await
                .expect("sites sequence");
        let statistic_seq: i64 =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'site_statistics'")
                .fetch_one(database.pool())
                .await
                .expect("site_statistics sequence");
        assert!(user_seq >= 9, "users high-water lost: {user_seq}");
        assert!(site_seq >= 11, "sites high-water lost: {site_seq}");
        assert!(
            statistic_seq >= 9,
            "site_statistics high-water lost: {statistic_seq}"
        );
        let new_user = sqlx::query("INSERT INTO users (name) VALUES ('after-migration')")
            .execute(database.pool())
            .await
            .expect("new user");
        assert!(new_user.last_insert_rowid() > 9);
        let new_site = sqlx::query(
            "INSERT INTO sites (name, domain, url, updated_at) \
             VALUES ('After', 'after.example.com', 'https://after.example.com', 1)",
        )
        .execute(database.pool())
        .await
        .expect("new site");
        assert!(new_site.last_insert_rowid() > 11);
        let new_statistic = sqlx::query(
            "INSERT INTO site_statistics (domain, updated_at) VALUES ('after.example.com', 1)",
        )
        .execute(database.pool())
        .await
        .expect("new statistic");
        assert!(new_statistic.last_insert_rowid() > 9);
        database.close().await;
    }

    #[tokio::test]
    async fn completed_backfill_marker_deletion_does_not_wash_plaintext_tamper() {
        let dir = temp_dir("backfill-marker-delete");
        let db_path = dir.path().join("omnipilot.db");
        let vault = CredentialVault::from_master_key(&[11_u8; 32]).expect("vault");
        let tampered_value = json!("tampered-plaintext-after-marker-delete").to_string();
        {
            let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
                .await
                .expect("fresh database");
            sqlx::query("INSERT INTO system_settings (key, value) VALUES ('custom.secret', ?)")
                .bind(json!("original-plaintext").to_string())
                .execute(database.pool())
                .await
                .expect("plaintext setting");
            database
                .migrate_credentials(&vault)
                .await
                .expect("completed backfill");
            let pending = crate::credential_migration::pending_marker_path(&db_path);
            assert!(
                !crate::credential_migration::pending_marker_exists(&pending).expect("pending")
            );
            sqlx::query("UPDATE system_settings SET value = ? WHERE key = 'custom.secret'")
                .bind(&tampered_value)
                .execute(database.pool())
                .await
                .expect("tamper setting");
            sqlx::query("DELETE FROM schema_meta WHERE key = 'credential_backfill_v1'")
                .execute(database.pool())
                .await
                .expect("delete completion marker");
            database.close().await;
        }
        // 重启：0004 早已应用且无外部 pending 文件，删掉 schema_meta 行也不能重新进入明文回填。
        let restarted = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("restart database");
        let result = restarted.migrate_credentials(&vault).await;
        assert!(
            matches!(result, Err(crate::StorageError::Encryption(_))),
            "plaintext tamper with deleted marker must fail closed: {result:?}"
        );
        let raw: String =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'custom.secret'")
                .fetch_one(restarted.pool())
                .await
                .expect("raw setting");
        assert_eq!(
            raw, tampered_value,
            "tampered plaintext must not be washed into ciphertext"
        );
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'credential_backfill_v1'",
        )
        .fetch_optional(restarted.pool())
        .await
        .expect("marker");
        assert!(
            marker.is_none(),
            "failed strict validation must not write done marker"
        );
        restarted.close().await;
    }
    #[tokio::test]
    async fn phase8b_upgrade_from_0010_preserves_rows_foreign_keys_and_indexes() {
        let dir = temp_dir("phase8b-upgrade-0010");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("phase8b-upgrade-0010-migrations");
        copy_migrations_through(legacy_migrations.path(), 10);
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("legacy pool connects");
        sqlx::migrate::Migrator::new(legacy_migrations.path())
            .await
            .expect("legacy migrator loads")
            .run(&pool)
            .await
            .expect("legacy migrations apply");
        sqlx::query(
            "INSERT INTO users (id, name, is_active, is_superuser) VALUES (1, 'legacy', 1, 1)",
        )
        .execute(&pool)
        .await
        .expect("legacy user");
        sqlx::query(
            "INSERT INTO library_roots (id, name, kind, path, created_at, updated_at) VALUES (7, 'Legacy Music', 'music', '/library/legacy', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("legacy root");
        sqlx::query(
            "INSERT INTO library_items (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at) VALUES (11, 7, NULL, 'MusicAlbum', 'Album', 'album', '/library/legacy/album', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("legacy album");
        sqlx::query(
            "INSERT INTO library_items (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at) VALUES (12, 7, 11, 'Audio', 'Track', 'track', '/library/legacy/album/track.flac', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("legacy track");
        sqlx::query(
            "INSERT INTO user_play_states (user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at) VALUES (1, 12, 12345, 1, 3, 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("legacy play state");
        // 删除最高 ID 的行以制造“序列高水位 > 现存最大 ID”的空洞：迁移重建表后
        // AUTOINCREMENT 绝不能复用被删除的 9/13。
        sqlx::query(
            "INSERT INTO library_roots (id, name, kind, path, created_at, updated_at) VALUES (9, 'Deleted Root', 'movies', '/library/deleted-root', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("deleted legacy root");
        sqlx::query(
            "INSERT INTO library_items (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at) VALUES (13, 7, NULL, 'Movie', 'Deleted Movie', 'deleted movie', '/library/legacy/deleted.mkv', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("deleted legacy movie");
        sqlx::query("DELETE FROM library_roots WHERE id = 9")
            .execute(&pool)
            .await
            .expect("delete highest root id");
        sqlx::query("DELETE FROM library_items WHERE id = 13")
            .execute(&pool)
            .await
            .expect("delete highest item id");
        pool.close().await;

        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("upgrade to 0011");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions");
        assert_eq!(
            versions,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );

        // 既有行与自增 ID 保留，新元数据列默认 NULL。
        let root_kind: String = sqlx::query_scalar("SELECT kind FROM library_roots WHERE id = 7")
            .fetch_one(database.pool())
            .await
            .expect("legacy root preserved");
        assert_eq!(root_kind, "music");
        let (title, artist): (String, Option<String>) =
            sqlx::query_as("SELECT title, artist FROM library_items WHERE id = 11")
                .fetch_one(database.pool())
                .await
                .expect("legacy album preserved");
        assert_eq!(title, "Album");
        assert_eq!(artist, None);
        let ticks: i64 = sqlx::query_scalar(
            "SELECT position_ticks FROM user_play_states WHERE user_id = 1 AND item_id = 12",
        )
        .fetch_one(database.pool())
        .await
        .expect("legacy play state preserved");
        assert_eq!(ticks, 12345);

        // 新 CHECK 约束允许 audiobooks / Audiobook，且 AUTOINCREMENT 高水位延续被删除的
        // 最大 ID（root 9 -> 下一个 10；item 13 -> 下一个 14），绝不复用。
        let forbidden = sqlx::query(
            "INSERT INTO library_roots (name, kind, path, strm_enabled, created_at, updated_at) VALUES ('Bad Books', 'audiobooks', '/library/bad-books', 1, 200, 200)",
        )
        .execute(database.pool())
        .await;
        assert!(
            forbidden.is_err(),
            "audiobooks roots must reject strm_enabled = 1 via CHECK constraint"
        );
        sqlx::query(
            "INSERT INTO library_roots (name, kind, path, created_at, updated_at) VALUES ('Books', 'audiobooks', '/library/books', 200, 200)",
        )
        .execute(database.pool())
        .await
        .expect("audiobooks root insert");
        let new_root_id: i64 =
            sqlx::query_scalar("SELECT id FROM library_roots WHERE name = 'Books'")
                .fetch_one(database.pool())
                .await
                .expect("new root id");
        assert_eq!(
            new_root_id, 10,
            "autoincrement must continue at old_max + 1 and never reuse deleted id 9"
        );
        sqlx::query(
            "INSERT INTO library_items (root_id, item_type, title, sort_title, path, created_at, updated_at, artist, album_artist, narrator, genre, bitrate_kbps) VALUES (?, 'Audiobook', 'Book', 'book', '/library/books/book.m4b', 200, 200, 'Author', 'Author', 'Narrator', 'Fantasy', 128)",
        )
        .bind(new_root_id)
        .execute(database.pool())
        .await
        .expect("audiobook item insert");
        let (book_id, book_artist): (i64, Option<String>) =
            sqlx::query_as("SELECT id, artist FROM library_items WHERE item_type = 'Audiobook'")
                .fetch_one(database.pool())
                .await
                .expect("audiobook row");
        assert_eq!(
            book_id, 14,
            "item autoincrement must continue at old_max + 1 and never reuse deleted id 13"
        );
        assert_eq!(book_artist.as_deref(), Some("Author"));

        // 子表外键在新表上继续生效：删除根目录级联删除条目与播放状态。
        sqlx::query("DELETE FROM library_roots WHERE id = 7")
            .execute(database.pool())
            .await
            .expect("delete legacy root");
        let remaining_items: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM library_items WHERE root_id = 7")
                .fetch_one(database.pool())
                .await
                .expect("items count");
        assert_eq!(remaining_items, 0);
        let remaining_states: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_play_states")
            .fetch_one(database.pool())
            .await
            .expect("states count");
        assert_eq!(remaining_states, 0);

        // 重建后的索引全部存在。
        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name IN ('library_roots', 'library_items')",
        )
        .fetch_all(database.pool())
        .await
        .expect("indexes");
        for expected in [
            "ix_library_items_root",
            "ix_library_items_parent",
            "ix_library_items_type",
            "ix_library_items_path",
            "ix_library_items_updated",
            "ux_library_items_root_path",
            "ix_library_items_artist",
            "ix_library_items_album_artist",
        ] {
            assert!(
                indexes.iter().any(|name| name == expected),
                "missing index {expected}: {indexes:?}"
            );
        }
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(database.pool())
            .await
            .expect("foreign key check");
        assert!(
            violations.is_empty(),
            "foreign key violations after rebuild"
        );
        // Phase 8B 红队 m4 要求的反向索引/最近播放索引必须存在。
        let extra_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN ('ix_subsonic_stars_item', 'ix_audiobook_progress_item', 'ix_user_play_states_recent') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("extra indexes");
        assert_eq!(
            extra_indexes,
            vec![
                "ix_audiobook_progress_item",
                "ix_subsonic_stars_item",
                "ix_user_play_states_recent"
            ]
        );
        let fk_enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(database.pool())
            .await
            .expect("foreign_keys pragma");
        assert_eq!(
            fk_enabled, 1,
            "foreign keys must be re-enabled after migrations"
        );

        // 新表全部创建。
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('subsonic_credentials', 'subsonic_stars', 'abs_sessions', 'audiobook_progress') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("new tables");
        assert_eq!(
            tables,
            vec![
                "abs_sessions",
                "audiobook_progress",
                "subsonic_credentials",
                "subsonic_stars"
            ]
        );
    }
    #[tokio::test]
    async fn virtual_library_upgrade_from_0012_preserves_high_water_and_adds_columns() {
        let dir = temp_dir("virtual-library-upgrade-0012");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("virtual-library-upgrade-0012-migrations");
        copy_migrations_through(legacy_migrations.path(), 12);
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("legacy pool connects");
        sqlx::migrate::Migrator::new(legacy_migrations.path())
            .await
            .expect("legacy migrator loads")
            .run(&pool)
            .await
            .expect("legacy migrations apply");
        sqlx::query(
            "INSERT INTO library_roots (id, name, kind, path, created_at, updated_at) VALUES (2, 'Legacy Movies', 'movies', '/library/legacy-movies', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("legacy root");
        sqlx::query(
            "INSERT INTO library_roots (id, name, kind, path, created_at, updated_at) VALUES (5, 'Deleted Root', 'tvshows', '/library/deleted-root', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("deleted legacy root");
        sqlx::query(
            "INSERT INTO library_items (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at) VALUES (10, 2, NULL, 'Movie', 'Legacy Movie', 'legacy movie', '/library/legacy-movies/legacy.mkv', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("legacy movie");
        sqlx::query(
            "INSERT INTO library_items (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at) VALUES (11, 2, NULL, 'Movie', 'Deleted Movie', 'deleted movie', '/library/legacy-movies/deleted.mkv', 100, 100)",
        )
        .execute(&pool)
        .await
        .expect("deleted legacy movie");
        sqlx::query("DELETE FROM library_roots WHERE id = 5")
            .execute(&pool)
            .await
            .expect("delete highest root id");
        sqlx::query("DELETE FROM library_items WHERE id = 11")
            .execute(&pool)
            .await
            .expect("delete highest item id");
        pool.close().await;

        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("upgrade to 0013");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions");
        assert_eq!(
            versions,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );

        // 高水位保留：被删除的 5/11 不得复用。
        let root_seq: i64 =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'library_roots'")
                .fetch_one(database.pool())
                .await
                .expect("root sequence");
        assert!(root_seq >= 5, "root sequence high-water lost: {root_seq}");
        let item_seq: i64 =
            sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'library_items'")
                .fetch_one(database.pool())
                .await
                .expect("item sequence");
        assert!(item_seq >= 11, "item sequence high-water lost: {item_seq}");
        let new_root = sqlx::query(
            "INSERT INTO library_roots (name, kind, path, created_at, updated_at) VALUES ('Mixed', 'mixed', '/library/mixed', 200, 200)",
        )
        .execute(database.pool())
        .await
        .expect("insert mixed root");
        assert!(new_root.last_insert_rowid() > 5);
        let new_item = sqlx::query(
            "INSERT INTO library_items (root_id, item_type, title, sort_title, path, created_at, updated_at) VALUES (2, 'Movie', 'New', 'new', '/library/legacy-movies/new.mkv', 200, 200)",
        )
        .execute(database.pool())
        .await
        .expect("insert new item");
        assert!(new_item.last_insert_rowid() > 11);

        // 既有行保留且新增列取默认值。
        use sqlx::Row as _;
        let row = sqlx::query(
            "SELECT metadata_locked, source_dev, source_ino, downloader_id, torrent_hash, missing_since FROM library_items WHERE id = 10",
        )
        .fetch_one(database.pool())
        .await
        .expect("legacy item preserved");
        let metadata_locked: i64 = row.try_get("metadata_locked").expect("metadata_locked");
        assert_eq!(metadata_locked, 0);
        let source_dev: Option<i64> = row.try_get("source_dev").expect("source_dev");
        assert!(source_dev.is_none());
        let source_ino: Option<i64> = row.try_get("source_ino").expect("source_ino");
        assert!(source_ino.is_none());
        let downloader_id: Option<i64> = row.try_get("downloader_id").expect("downloader_id");
        assert!(downloader_id.is_none());
        let torrent_hash: Option<String> = row.try_get("torrent_hash").expect("torrent_hash");
        assert!(torrent_hash.is_none());
        let missing_since: Option<i64> = row.try_get("missing_since").expect("missing_since");
        assert!(missing_since.is_none());
        let root_dev: Option<i64> =
            sqlx::query_scalar("SELECT root_dev FROM library_roots WHERE id = 2")
                .fetch_one(database.pool())
                .await
                .expect("legacy root preserved");
        assert!(root_dev.is_none());
        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN ('ix_library_items_root_inode', 'ix_library_items_torrent', 'ix_library_items_root_tmdb', 'ix_library_items_missing', 'ix_library_subtitles_item') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("new indexes");
        assert_eq!(
            indexes,
            vec![
                "ix_library_items_missing",
                "ix_library_items_root_inode",
                "ix_library_items_root_tmdb",
                "ix_library_items_torrent",
                "ix_library_subtitles_item"
            ]
        );

        // library_subtitles 随条目级联删除。
        sqlx::query(
            "INSERT INTO library_subtitles (item_id, stored_name, format, is_default, is_forced, file_size, created_at) VALUES (10, 'abc.srt', 'srt', 0, 0, 12, 100)",
        )
        .execute(database.pool())
        .await
        .expect("subtitle insert");
        sqlx::query("DELETE FROM library_items WHERE id = 10")
            .execute(database.pool())
            .await
            .expect("item delete");
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM library_subtitles")
            .fetch_one(database.pool())
            .await
            .expect("subtitle count");
        assert_eq!(remaining, 0, "subtitles must cascade with item delete");
        let fk_enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(database.pool())
            .await
            .expect("foreign_keys pragma");
        assert_eq!(fk_enabled, 1);
    }
}
