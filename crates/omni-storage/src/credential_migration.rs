//! 启动期凭据迁移：把旧明文与旧表 AAD 密文迁移为 Route A AEAD 密文。
//!
//! 协议分三阶段：
//! 0. 若 `schema_meta.credential_backfill_v1 = done`，只做全量校验，禁止再
//!    加密任何非 `enc:v1:` 值；
//! 1. 仅当本次启动刚应用 0004 迁移或 data_dir 存在 `0600` 外部 pending 标记时，
//!    执行一次只读 preflight 验证全部已有密文可解密（含旧 `site` AAD）；
//! 2. 单事务原子回填后执行 `secure_delete + VACUUM + wal_checkpoint(TRUNCATE)`
//!    （checkpoint 总墙钟硬限 3 秒、临时 `busy_timeout=100` 后恢复），仅当
//!    `busy == 0` 全部成功后才写入完成标记并删除 pending；常态启动只做严格
//!    fail-closed 校验，绝不把明文重新加密洗白。

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::sqlite::SqliteConnection;
use sqlx::{Row as _, SqlitePool};

use crate::error::StorageError;
use crate::system_settings::is_sensitive_setting_key;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const SITE_CREDENTIAL_COLUMNS: &[&str] = &["rss", "cookie", "apikey", "token", "note"];
const BACKFILL_MARKER_KEY: &str = "credential_backfill_v1";
const BACKFILL_MARKER_DONE: &str = "done";
/// 外部崩溃恢复标记文件名；仅在升级 0004 或该文件存在时允许明文回填。
pub(crate) const CREDENTIAL_BACKFILL_PENDING_FILE: &str = ".credential_backfill_pending";
const CHECKPOINT_TOTAL_BUDGET: Duration = Duration::from_secs(3);
const CHECKPOINT_BUSY_TIMEOUT_MS: u32 = 100;
const CHECKPOINT_RETRY_DELAY: Duration = Duration::from_millis(25);

struct SiteUpdate {
    id: i64,
    column: &'static str,
    plaintext: String,
}

struct DownloaderUpdate {
    id: i64,
    plaintext: String,
}

pub(crate) async fn run(
    pool: &SqlitePool,
    vault: &CredentialVault,
    database_path: Option<&Path>,
    initial_allowance: &AtomicBool,
) -> Result<(), StorageError> {
    let pending_path = database_path.map(pending_marker_path);
    let pending_exists = match pending_path.as_deref() {
        Some(path) => pending_marker_exists(path)?,
        None => false,
    };
    if backfill_done(pool).await? {
        validate_all_credentials(pool, vault).await?;
        if let Some(path) = pending_path.as_deref() {
            if pending_exists {
                remove_pending_marker(path)?;
            }
        }
        initial_allowance.store(false, Ordering::SeqCst);
        return Ok(());
    }

    // 常态启动（非刚升 0004 且无外部 pending 标记）绝不进入明文回填模式：
    // 即使 schema_meta 完成行被删除，也只能严格校验已有密文，明文篡改直接失败。
    let allow_backfill = pending_exists || initial_allowance.load(Ordering::SeqCst);
    if !allow_backfill {
        validate_all_credentials(pool, vault).await?;
        mark_backfill_done(pool).await?;
        return Ok(());
    }

    // 执行回填前落盘外部 pending 标记；崩溃后下次启动凭该文件恢复一次回填。
    if let Some(path) = pending_path.as_deref() {
        write_pending_marker(path)?;
    }

    // 阶段一：只读 preflight。任何已有密文解密失败都在此返回，数据库零改动。
    let mut setting_updates: Vec<(String, String)> = Vec::new();
    let setting_rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT key, value FROM system_settings")
            .fetch_all(pool)
            .await?;
    for (key, raw) in setting_rows {
        if !is_sensitive_setting_key(&key) {
            continue;
        }
        let Some(raw) = raw else {
            continue;
        };
        if raw.starts_with(CIPHERTEXT_PREFIX) {
            vault.decrypt_field("system_settings", "value", &key, &raw)?;
        } else {
            setting_updates.push((key, raw));
        }
    }

    let mut otp_updates: Vec<(i64, String)> = Vec::new();
    let user_rows = sqlx::query("SELECT id, otp_secret FROM users ORDER BY id")
        .fetch_all(pool)
        .await?;
    for row in user_rows {
        let id: i64 = row.try_get("id")?;
        let raw: Option<String> = row.try_get("otp_secret")?;
        let Some(raw) = raw else {
            continue;
        };
        if raw.starts_with(CIPHERTEXT_PREFIX) {
            vault.decrypt_field("users", "otp_secret", id, &raw)?;
        } else {
            otp_updates.push((id, raw));
        }
    }

    let mut site_updates: Vec<SiteUpdate> = Vec::new();
    let site_rows =
        sqlx::query("SELECT id, rss, cookie, apikey, token, note FROM sites ORDER BY id")
            .fetch_all(pool)
            .await?;
    for row in site_rows {
        let id: i64 = row.try_get("id")?;
        for column in SITE_CREDENTIAL_COLUMNS {
            let raw: Option<String> = row.try_get(*column)?;
            let Some(raw) = raw else {
                continue;
            };
            if raw.starts_with(CIPHERTEXT_PREFIX) {
                match vault.decrypt_field("sites", column, id, &raw) {
                    Ok(_) => {}
                    Err(new_error) => match vault.decrypt_field("site", column, id, &raw) {
                        Ok(plaintext) => site_updates.push(SiteUpdate {
                            id,
                            column,
                            plaintext,
                        }),
                        Err(_) => return Err(new_error),
                    },
                }
            } else {
                site_updates.push(SiteUpdate {
                    id,
                    column,
                    plaintext: raw,
                });
            }
        }
    }

    let mut downloader_updates: Vec<DownloaderUpdate> = Vec::new();
    let downloader_rows = sqlx::query("SELECT id, password FROM downloaders ORDER BY id")
        .fetch_all(pool)
        .await?;
    for row in downloader_rows {
        let id: i64 = row.try_get("id")?;
        let raw: Option<String> = row.try_get("password")?;
        let Some(raw) = raw else {
            continue;
        };
        if raw.starts_with(CIPHERTEXT_PREFIX) {
            vault.decrypt_field("downloaders", "password", id, &raw)?;
        } else {
            downloader_updates.push(DownloaderUpdate { id, plaintext: raw });
        }
    }

    // 阶段二：单事务原子回填。
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for (key, raw) in &setting_updates {
        let encrypted = vault.encrypt_field("system_settings", "value", key, raw)?;
        sqlx::query("UPDATE system_settings SET value = ? WHERE key = ?")
            .bind(encrypted)
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }
    for (id, raw) in &otp_updates {
        let encrypted = vault.encrypt_field("users", "otp_secret", *id, raw)?;
        sqlx::query("UPDATE users SET otp_secret = ? WHERE id = ?")
            .bind(encrypted)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    for update in &site_updates {
        let encrypted =
            vault.encrypt_field("sites", update.column, update.id, &update.plaintext)?;
        let sql = match update.column {
            "rss" => "UPDATE sites SET rss = ? WHERE id = ?",
            "cookie" => "UPDATE sites SET cookie = ? WHERE id = ?",
            "apikey" => "UPDATE sites SET apikey = ? WHERE id = ?",
            "token" => "UPDATE sites SET token = ? WHERE id = ?",
            "note" => "UPDATE sites SET note = ? WHERE id = ?",
            _ => {
                return Err(StorageError::InvalidData(
                    "unknown site credential column".to_owned(),
                ));
            }
        };
        sqlx::query(sql)
            .bind(encrypted)
            .bind(update.id)
            .execute(&mut *tx)
            .await?;
    }
    for update in &downloader_updates {
        let encrypted =
            vault.encrypt_field("downloaders", "password", update.id, &update.plaintext)?;
        sqlx::query("UPDATE downloaders SET password = ? WHERE id = ?")
            .bind(encrypted)
            .bind(update.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    // Scrub 与 checkpoint 校验；只有全部成功才写完成标记并删除外部 pending。
    scrub_and_checkpoint(pool).await?;
    mark_backfill_done(pool).await?;
    if let Some(path) = pending_path.as_deref() {
        remove_pending_marker(path)?;
    }
    initial_allowance.store(false, Ordering::SeqCst);
    Ok(())
}

/// 外部 pending 标记路径：位于数据库文件所在目录（data_dir）。
pub(crate) fn pending_marker_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(CREDENTIAL_BACKFILL_PENDING_FILE)
}

pub(crate) fn pending_marker_exists(path: &Path) -> Result<bool, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(StorageError::InvalidData(format!(
                    "credential backfill pending marker {} must be a regular file",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StorageError::Io(error)),
    }
}

pub(crate) fn write_pending_marker(path: &Path) -> Result<(), StorageError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(StorageError::InvalidData(format!(
                "credential backfill pending marker {} must be a regular file",
                path.display()
            )));
        }
    } else if let Err(error) = fs::symlink_metadata(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(StorageError::Io(error));
        }
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(b"pending\n")?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn remove_pending_marker(path: &Path) -> Result<(), StorageError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StorageError::Io(error)),
    }
}

async fn backfill_done(pool: &SqlitePool) -> Result<bool, StorageError> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(BACKFILL_MARKER_KEY)
        .fetch_optional(pool)
        .await?;
    match value.as_deref() {
        None => Ok(false),
        Some(BACKFILL_MARKER_DONE) => Ok(true),
        Some(other) => Err(StorageError::InvalidData(format!(
            "unexpected credential backfill marker: {other}"
        ))),
    }
}

async fn mark_backfill_done(pool: &SqlitePool) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(BACKFILL_MARKER_KEY)
    .bind(BACKFILL_MARKER_DONE)
    .execute(pool)
    .await?;
    Ok(())
}

async fn validate_all_credentials(
    pool: &SqlitePool,
    vault: &CredentialVault,
) -> Result<(), StorageError> {
    let setting_rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT key, value FROM system_settings")
            .fetch_all(pool)
            .await?;
    for (key, raw) in setting_rows {
        if !is_sensitive_setting_key(&key) {
            continue;
        }
        let Some(raw) = raw else {
            continue;
        };
        require_ciphertext(&raw, &format!("system_settings.{key}"))?;
        vault.decrypt_field("system_settings", "value", &key, &raw)?;
    }

    let user_rows = sqlx::query("SELECT id, otp_secret FROM users ORDER BY id")
        .fetch_all(pool)
        .await?;
    for row in user_rows {
        let id: i64 = row.try_get("id")?;
        let raw: Option<String> = row.try_get("otp_secret")?;
        let Some(raw) = raw else {
            continue;
        };
        require_ciphertext(&raw, &format!("users.otp_secret[{id}]"))?;
        vault.decrypt_field("users", "otp_secret", id, &raw)?;
    }

    let site_rows =
        sqlx::query("SELECT id, rss, cookie, apikey, token, note FROM sites ORDER BY id")
            .fetch_all(pool)
            .await?;
    for row in site_rows {
        let id: i64 = row.try_get("id")?;
        for column in SITE_CREDENTIAL_COLUMNS {
            let raw: Option<String> = row.try_get(*column)?;
            let Some(raw) = raw else {
                continue;
            };
            require_ciphertext(&raw, &format!("sites.{column}[{id}]"))?;
            vault.decrypt_field("sites", column, id, &raw)?;
        }
    }

    let downloader_rows = sqlx::query("SELECT id, password FROM downloaders ORDER BY id")
        .fetch_all(pool)
        .await?;
    for row in downloader_rows {
        let id: i64 = row.try_get("id")?;
        let raw: Option<String> = row.try_get("password")?;
        let Some(raw) = raw else {
            continue;
        };
        require_ciphertext(&raw, &format!("downloaders.password[{id}]"))?;
        vault.decrypt_field("downloaders", "password", id, &raw)?;
    }

    // Phase 5：媒体服务器 API Key 在 0007 迁移时即为新表，不存在历史明文，
    // 因此只做严格校验：非 `enc:v1:` 值或篡改密文一律 fail-closed。
    let media_server_rows = sqlx::query("SELECT id, api_key FROM media_servers ORDER BY id")
        .fetch_all(pool)
        .await?;
    for row in media_server_rows {
        let id: i64 = row.try_get("id")?;
        let raw: Option<String> = row.try_get("api_key")?;
        let Some(raw) = raw else {
            continue;
        };
        require_ciphertext(&raw, &format!("media_servers.api_key[{id}]"))?;
        vault.decrypt_field("media_servers", "api_key", id, &raw)?;
    }
    Ok(())
}

fn require_ciphertext(raw: &str, label: &str) -> Result<(), StorageError> {
    if raw.starts_with(CIPHERTEXT_PREFIX) {
        Ok(())
    } else {
        Err(StorageError::Encryption(format!(
            "credential {label} is not encrypted after completed backfill"
        )))
    }
}

async fn scrub_and_checkpoint(pool: &SqlitePool) -> Result<(), StorageError> {
    let mut connection = pool.acquire().await?;
    sqlx::query("PRAGMA secure_delete = ON")
        .execute(&mut *connection)
        .await?;
    checkpoint_truncate(&mut connection).await?;
    sqlx::query("VACUUM").execute(&mut *connection).await?;
    checkpoint_truncate(&mut connection).await?;
    Ok(())
}

async fn checkpoint_truncate(connection: &mut SqliteConnection) -> Result<(), StorageError> {
    let original_busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(&mut *connection)
        .await?;
    sqlx::query(&format!(
        "PRAGMA busy_timeout = {CHECKPOINT_BUSY_TIMEOUT_MS}"
    ))
    .execute(&mut *connection)
    .await?;
    let result = checkpoint_truncate_bounded(connection).await;
    let restore = sqlx::query(&format!("PRAGMA busy_timeout = {original_busy_timeout}"))
        .execute(&mut *connection)
        .await;
    match result {
        Err(error) => Err(error),
        Ok(()) => restore.map(|_| ()).map_err(StorageError::from),
    }
}

async fn checkpoint_truncate_bounded(
    connection: &mut SqliteConnection,
) -> Result<(), StorageError> {
    let deadline = tokio::time::Instant::now() + CHECKPOINT_TOTAL_BUDGET;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(checkpoint_busy_error());
        }
        let remaining = deadline.saturating_duration_since(now);
        let row = match tokio::time::timeout(
            remaining.min(Duration::from_millis(500)),
            sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").fetch_one(&mut *connection),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => return Err(checkpoint_busy_error()),
        };
        let busy: i64 = row.try_get(0)?;
        if busy == 0 {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(checkpoint_busy_error());
        }
        let sleep_for = CHECKPOINT_RETRY_DELAY.min(deadline.saturating_duration_since(now));
        if !sleep_for.is_zero() {
            tokio::time::sleep(sleep_for).await;
        }
    }
}

fn checkpoint_busy_error() -> StorageError {
    StorageError::InvalidData(
        "wal_checkpoint(TRUNCATE) remained busy after credential scrub".to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::database::Database;
    use crate::test_support::temp_dir;

    #[tokio::test]
    async fn checkpoint_truncate_fails_within_budget_when_read_transaction_held() {
        let dir = temp_dir("checkpoint-budget");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        // WAL 读事务由只读读池持有；写池的单连接仍可独立执行 checkpoint 并
        // 在预算内观测到 busy，不会被读事务占住连接。
        let mut reader = database
            .read_pool()
            .acquire()
            .await
            .expect("reader connection");
        sqlx::query("BEGIN")
            .execute(&mut *reader)
            .await
            .expect("begin read transaction");
        let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM system_settings")
            .fetch_one(&mut *reader)
            .await
            .expect("establish read snapshot");
        let mut connection = database
            .write_pool()
            .acquire()
            .await
            .expect("checkpoint connection");
        let started = Instant::now();
        let error = checkpoint_truncate(&mut connection)
            .await
            .expect_err("active reader must make checkpoint busy");
        let elapsed = started.elapsed();
        assert!(
            matches!(error, StorageError::InvalidData(_)),
            "unexpected checkpoint error: {error:?}"
        );
        assert!(
            elapsed <= Duration::from_millis(3500),
            "checkpoint must fail within 3.5s, took {elapsed:?}"
        );
        let restored_busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&mut *connection)
            .await
            .expect("busy_timeout query");
        assert_eq!(
            restored_busy_timeout, 5_000,
            "busy_timeout must be restored after bounded checkpoint"
        );
        sqlx::query("ROLLBACK")
            .execute(&mut *reader)
            .await
            .expect("rollback reader");
        drop(connection);
        drop(reader);
        database.close().await;
    }
}
