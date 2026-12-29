use argon2::password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier as _, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};

use crate::error::StorageError;

/// Argon2id 使用的内存开销（KiB）。
///
/// Phase 1 的发布进程常驻 RSS 硬上限为 15 MB，因此采用 4 MiB 内存、
/// 3 轮迭代、单并行度的 Argon2id 参数，在保持纯 Rust 常量时间校验的同时
/// 为运行时与 SQLite 留出内存预算。
pub(crate) const PASSWORD_MEMORY_KIB: u32 = 4_096;
/// Argon2id 迭代轮数。
pub(crate) const PASSWORD_TIME_COST: u32 = 3;
/// Argon2id 并行度。
pub(crate) const PASSWORD_PARALLELISM: u32 = 1;

const SALT_BYTES: usize = 16;
const MAX_PHC_MEMORY_KIB: u32 = 65_536;

fn hasher() -> Result<Argon2<'static>, StorageError> {
    let params = Params::new(
        PASSWORD_MEMORY_KIB,
        PASSWORD_TIME_COST,
        PASSWORD_PARALLELISM,
        None,
    )
    .map_err(|error| StorageError::PasswordHash(error.to_string()))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

/// 使用独立随机盐生成 Argon2id PHC 字符串。
pub fn hash_password(password: &str) -> Result<String, StorageError> {
    let mut salt_bytes = [0_u8; SALT_BYTES];
    getrandom::fill(&mut salt_bytes)
        .map_err(|error| StorageError::PasswordHash(format!("salt generation failed: {error}")))?;
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|error| StorageError::PasswordHash(error.to_string()))?;
    let hasher = hasher()?;
    let hash = hasher
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| StorageError::PasswordHash(error.to_string()))?;
    Ok(hash.to_string())
}

/// 常量时间校验密码与 PHC 哈希；格式异常、非 argon2id、内存参数超限或校验失败均返回 `false`。
#[must_use]
pub fn verify_password(password: &str, encoded_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(encoded_hash) else {
        return false;
    };
    if parsed.algorithm.as_str() != "argon2id" {
        return false;
    }
    let Ok(params) = Params::try_from(&parsed) else {
        return false;
    };
    if params.m_cost() > MAX_PHC_MEMORY_KIB {
        return false;
    }
    let hasher = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    hasher.verify_password(password.as_bytes(), &parsed).is_ok()
}

#[cfg(test)]
mod tests {
    use super::{PASSWORD_MEMORY_KIB, hash_password, verify_password};

    #[test]
    fn hash_uses_random_salt_and_argon2id() {
        let first = hash_password("correct horse battery staple").expect("hash succeeds");
        let second = hash_password("correct horse battery staple").expect("hash succeeds");
        assert_ne!(first, second, "each hash must use an independent salt");
        assert!(first.starts_with("$argon2id$"));
        assert!(first.contains(&format!("m={PASSWORD_MEMORY_KIB}")));
    }

    #[test]
    fn verify_accepts_correct_password_and_rejects_wrong_one() {
        let hash = hash_password("s3cret-pass").expect("hash succeeds");
        assert!(verify_password("s3cret-pass", &hash));
        assert!(!verify_password("wrong-pass", &hash));
        assert!(!verify_password("", &hash));
    }

    #[test]
    fn malformed_hash_is_rejected_without_panicking() {
        assert!(!verify_password("anything", "not-a-phc-string"));
        assert!(!verify_password("anything", ""));
        assert!(!verify_password(
            "anything",
            "$argon2id$v=19$m=4096,t=3,p=1$bad"
        ));
    }

    #[test]
    fn non_argon2id_and_excessive_memory_hashes_are_rejected() {
        let argon2i =
            "$argon2i$v=19$m=4096,t=3,p=1$c29tZXNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(!verify_password("anything", argon2i));

        let huge_memory = "$argon2id$v=19$m=1048576,t=3,p=1$c29tZXNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(!verify_password("anything", huge_memory));
    }
}
