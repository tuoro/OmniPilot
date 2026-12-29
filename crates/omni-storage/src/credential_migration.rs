//! 启动期凭据回填：把旧明文与旧表 AAD 密文迁移为 Route A AEAD 密文。
//!
//! 0004 只做 schema/键名迁移，无法在 SQL 中执行 AEAD；本模块在
//! [`crate::Database::migrate_credentials`] 中完成加密回填，并在发生变更后执行
//! `secure_delete + VACUUM + WAL TRUNCATE`，确保旧页与 WAL 中不残留明文凭据。

use sqlx::{Row as _, SqlitePool};

use crate::error::StorageError;
use crate::system_settings::{SENSITIVE_SETTING_KEYS, is_sensitive_setting_key};
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const SITE_CREDENTIAL_COLUMNS: &[&str] = &["rss", "cookie", "apikey", "token", "note"];

pub(crate) async fn run(pool: &SqlitePool, vault: &CredentialVault) -> Result<(), StorageError> {
    let mut changed = false;

    // 1. system_settings 敏感键：旧库为 JSON 明文，Route A 统一加密 JSON 文本。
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
            continue;
        }
        let encrypted = vault.encrypt_field("system_settings", "value", &key, &raw)?;
        sqlx::query("UPDATE system_settings SET value = ? WHERE key = ?")
            .bind(encrypted)
            .bind(&key)
            .execute(pool)
            .await?;
        changed = true;
    }

    // 2. users.otp_secret：旧库明文，Route A 使用 users 表 + 行 ID AAD 加密。
    let user_rows: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, otp_secret FROM users WHERE otp_secret IS NOT NULL")
            .fetch_all(pool)
            .await?;
    for (id, raw) in user_rows {
        let Some(raw) = raw else {
            continue;
        };
        if raw.starts_with(CIPHERTEXT_PREFIX) {
            vault.decrypt_field("users", "otp_secret", id, &raw)?;
            continue;
        }
        let encrypted = vault.encrypt_field("users", "otp_secret", id, &raw)?;
        sqlx::query("UPDATE users SET otp_secret = ? WHERE id = ?")
            .bind(encrypted)
            .bind(id)
            .execute(pool)
            .await?;
        changed = true;
    }

    // 3. sites 凭据与 note：旧库表名 site、旧 AAD `omnipilot:v1:site:{column}:{id}`。
    // 0004 已改名为 sites，因此需要先用旧 AAD 解密再以新 AAD 重加密。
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
                if vault.decrypt_field("sites", column, id, &raw).is_ok() {
                    continue;
                }
                let legacy_aad = CredentialVault::field_aad("site", column, id);
                let plaintext = vault.decrypt(&raw, &legacy_aad).map_err(|_| {
                    StorageError::Encryption(format!(
                        "site credential {column} for row {id} cannot be decrypted with Route A or legacy AAD"
                    ))
                })?;
                let encrypted = vault.encrypt_field("sites", column, id, &plaintext)?;
                update_site_column(pool, column, id, &encrypted).await?;
                changed = true;
            } else {
                // 旧版本遗留的明文凭据：立即加密回填。
                let encrypted = vault.encrypt_field("sites", column, id, &raw)?;
                update_site_column(pool, column, id, &encrypted).await?;
                changed = true;
            }
        }
    }

    if changed {
        scrub_old_pages(pool).await?;
    }
    let _ = SENSITIVE_SETTING_KEYS;
    Ok(())
}

async fn update_site_column(
    pool: &SqlitePool,
    column: &str,
    id: i64,
    encrypted: &str,
) -> Result<(), StorageError> {
    if !SITE_CREDENTIAL_COLUMNS.contains(&column) {
        return Err(StorageError::InvalidData(format!(
            "unexpected site credential column: {column}"
        )));
    }
    let sql = format!("UPDATE sites SET {column} = ? WHERE id = ?");
    sqlx::query(&sql)
        .bind(encrypted)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 清零已删除/覆盖的页并重建数据库文件，最后截断 WAL，避免旧明文残留在磁盘。
async fn scrub_old_pages(pool: &SqlitePool) -> Result<(), StorageError> {
    let mut connection = pool.acquire().await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut *connection)
        .await?;
    sqlx::query("PRAGMA secure_delete = ON")
        .execute(&mut *connection)
        .await?;
    sqlx::query("VACUUM").execute(&mut *connection).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut *connection)
        .await?;
    Ok(())
}
