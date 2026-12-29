//! 启动期凭据迁移：把旧明文与旧表 AAD 密文迁移为 Route A AEAD 密文。
//!
//! 协议分三阶段：
//! 0. 若 `schema_meta.credential_backfill_v1 = done`，只做全量校验，禁止再
//!    加密任何非 `enc:v1:` 值；
//! 1. 只读 preflight：改写前验证全部已有密文可解密（含旧 `site` AAD）；
//! 2. 单事务原子回填后执行 `secure_delete + VACUUM + wal_checkpoint(TRUNCATE)`，
//!    仅当 checkpoint 的 `busy == 0` 全部成功后才写入完成标记。

use std::time::Duration;

use sqlx::sqlite::SqliteConnection;
use sqlx::{Row as _, SqlitePool};

use crate::error::StorageError;
use crate::system_settings::is_sensitive_setting_key;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const SITE_CREDENTIAL_COLUMNS: &[&str] = &["rss", "cookie", "apikey", "token", "note"];
const BACKFILL_MARKER_KEY: &str = "credential_backfill_v1";
const BACKFILL_MARKER_DONE: &str = "done";
const CHECKPOINT_ATTEMPTS: usize = 20;
const CHECKPOINT_RETRY_DELAY: Duration = Duration::from_millis(25);

struct SiteUpdate {
    id: i64,
    column: &'static str,
    plaintext: String,
}

pub(crate) async fn run(pool: &SqlitePool, vault: &CredentialVault) -> Result<(), StorageError> {
    if backfill_done(pool).await? {
        validate_all_credentials(pool, vault).await?;
        return Ok(());
    }

    // Phase 1: read-only preflight. 任何已有密文解密失败都在此返回，数据库零改动。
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

    // Phase 2: 单事务原子回填。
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
    tx.commit().await?;

    // Scrub 与 checkpoint 校验；只有全部成功才写完成标记，崩溃窗口下次必重试。
    scrub_and_checkpoint(pool).await?;
    mark_backfill_done(pool).await?;
    Ok(())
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
    for _ in 0..CHECKPOINT_ATTEMPTS {
        let row = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&mut *connection)
            .await?;
        let busy: i64 = row.try_get(0)?;
        if busy == 0 {
            return Ok(());
        }
        tokio::time::sleep(CHECKPOINT_RETRY_DELAY).await;
    }
    Err(StorageError::InvalidData(
        "wal_checkpoint(TRUNCATE) remained busy after credential scrub".to_owned(),
    ))
}
