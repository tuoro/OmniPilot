//! 数据库敏感凭据的静态加密原语。
//!
//! 使用 XChaCha20-Poly1305（192-bit 随机 Nonce）与 HKDF-SHA256 派生 32 字节
//! 加密密钥，密文格式为 `enc:v1:<base64url_nopad(nonce || ciphertext_with_tag)>`。
//! AAD 由调用方传入，仓储层固定绑定为
//! `omnipilot:v1:{table}:{column}:{row_id}`，用于防止跨表、跨列与跨行替换密文。
//! 解密严格 fail-closed：缺少前缀、格式错误、认证标签校验失败或密钥不匹配
//! 都会返回 [`StorageError::Encryption`]，绝不把未解密的输入当作明文返回。

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead as _, AeadInOut as _, KeyInit as _, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::StorageError;

/// 密文版本前缀。
pub const CIPHERTEXT_PREFIX: &str = "enc:v1:";
/// XChaCha20-Poly1305 的 Nonce 字节数（192-bit）。
const NONCE_BYTES: usize = 24;
/// Poly1305 认证标签字节数。
const TAG_BYTES: usize = 16;
/// 主密钥材料的最小字节数。
const MIN_KEY_MATERIAL_BYTES: usize = 32;
/// HKDF-SHA256 固定盐（与 JWT/Cookie 密钥域完全隔离）。
const HKDF_SALT: &[u8] = b"omnipilot:credential-vault:v1:salt";
/// HKDF-SHA256 固定上下文。
const HKDF_INFO: &[u8] = b"omnipilot:credential-vault:v1:aead-key";

/// 凭据静态加密器。
///
/// 只常驻 32 字节 HKDF 派生密钥（`Zeroizing`，Drop 时清零），不缓存任何
/// 明文或密文；克隆会复制固定大小的密钥。`Debug` 输出严格脱敏。
#[derive(Clone)]
pub struct CredentialVault {
    key: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for CredentialVault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialVault")
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl CredentialVault {
    /// 从主密钥材料派生 AEAD 密钥（[`Self::from_master_key`] 的便捷别名）。
    ///
    /// 接受任意可转换为字节切片的主密钥材料（如 `&[u8; 32]`、`Vec<u8>`）。
    ///
    /// # Errors
    ///
    /// 主密钥材料不足 32 字节或 HKDF 扩展失败时返回 [`StorageError::Encryption`]。
    pub fn new<K: AsRef<[u8]>>(master_key: K) -> Result<Self, StorageError> {
        Self::from_master_key(master_key.as_ref())
    }

    /// 从主密钥材料派生 AEAD 密钥。
    ///
    /// `master_key` 必须至少 32 字节；内部使用 HKDF-SHA256 扩展为固定 32 字节
    /// 加密密钥，不保留原始主密钥材料。
    ///
    /// # Errors
    ///
    /// 主密钥材料不足 32 字节或 HKDF 扩展失败时返回 [`StorageError::Encryption`]。
    pub fn from_master_key(master_key: &[u8]) -> Result<Self, StorageError> {
        if master_key.len() < MIN_KEY_MATERIAL_BYTES {
            return Err(StorageError::Encryption(format!(
                "vault key material must be at least {MIN_KEY_MATERIAL_BYTES} bytes"
            )));
        }
        let hkdf = Hkdf::<Sha256>::new(Some(HKDF_SALT), master_key);
        let mut derived = Zeroizing::new([0_u8; 32]);
        hkdf.expand(HKDF_INFO, &mut derived[..])
            .map_err(|_| StorageError::Encryption("vault HKDF key derivation failed".to_owned()))?;
        Ok(Self { key: derived })
    }

    /// 从主密钥材料派生 AEAD 密钥（[`Self::from_master_key`] 的别名）。
    ///
    /// # Errors
    ///
    /// 主密钥材料不足 32 字节或 HKDF 扩展失败时返回 [`StorageError::Encryption`]。
    pub fn from_key_material<K: AsRef<[u8]>>(master_key: K) -> Result<Self, StorageError> {
        Self::from_master_key(master_key.as_ref())
    }

    /// 从主密钥材料派生 AEAD 密钥（[`Self::from_master_key`] 的别名）。
    ///
    /// # Errors
    ///
    /// 主密钥材料不足 32 字节或 HKDF 扩展失败时返回 [`StorageError::Encryption`]。
    pub fn from_key<K: AsRef<[u8]>>(master_key: K) -> Result<Self, StorageError> {
        Self::from_master_key(master_key.as_ref())
    }

    /// 使用 CSPRNG 生成 32 字节主密钥材料并构造加密器。
    ///
    /// # Errors
    ///
    /// 系统随机源失败时返回 [`StorageError::Encryption`]。
    pub fn generate() -> Result<Self, StorageError> {
        let mut material = Zeroizing::new([0_u8; MIN_KEY_MATERIAL_BYTES]);
        getrandom::fill(&mut material[..])
            .map_err(|error| StorageError::Encryption(format!("vault RNG failed: {error}")))?;
        Self::from_master_key(&material[..])
    }

    /// 计算字段绑定 AAD：`omnipilot:v1:{table}:{column}:{row_id}`。
    #[must_use]
    pub fn field_aad(table: &str, column: &str, row_id: i64) -> String {
        format!("omnipilot:v1:{table}:{column}:{row_id}")
    }

    /// 使用调用方提供的 AAD 加密 UTF-8 明文，返回 `enc:v1:<base64url_nopad>`。
    ///
    /// 每次调用使用新的 24 字节 CSPRNG Nonce，同一明文重复加密得到不同密文。
    ///
    /// # Errors
    ///
    /// 随机源失败、AEAD 加密失败或明文长度溢出时返回 [`StorageError::Encryption`]。
    pub fn encrypt(&self, plaintext: &str, aad: &str) -> Result<String, StorageError> {
        let cipher = XChaCha20Poly1305::new_from_slice(&self.key[..]).map_err(|_| {
            StorageError::Encryption("vault cipher initialization failed".to_owned())
        })?;
        let mut nonce = [0_u8; NONCE_BYTES];
        getrandom::fill(&mut nonce)
            .map_err(|error| StorageError::Encryption(format!("vault RNG failed: {error}")))?;
        let nonce = XNonce::try_from(&nonce[..])
            .map_err(|_| StorageError::Encryption("invalid nonce length".to_owned()))?;
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| StorageError::Encryption("credential encryption failed".to_owned()))?;
        let mut payload = Vec::with_capacity(NONCE_BYTES.saturating_add(ciphertext.len()));
        payload.extend_from_slice(&nonce);
        payload.extend_from_slice(&ciphertext);
        let encoded = URL_SAFE_NO_PAD.encode(&payload);
        let mut output =
            String::with_capacity(CIPHERTEXT_PREFIX.len().saturating_add(encoded.len()));
        output.push_str(CIPHERTEXT_PREFIX);
        output.push_str(&encoded);
        Ok(output)
    }

    /// 使用调用方提供的 AAD 解密 `enc:v1:` 密文。
    ///
    /// # Errors
    ///
    /// 前缀缺失、Base64 解码失败、长度非法、密钥不匹配、AAD 不匹配、认证标签
    /// 校验失败或明文非 UTF-8 时返回 [`StorageError::Encryption`]。
    pub fn decrypt(&self, ciphertext: &str, aad: &str) -> Result<String, StorageError> {
        let encoded = ciphertext.strip_prefix(CIPHERTEXT_PREFIX).ok_or_else(|| {
            StorageError::Encryption("credential ciphertext has no enc:v1 prefix".to_owned())
        })?;
        let mut payload = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| {
            StorageError::Encryption("credential ciphertext is not valid base64url".to_owned())
        })?;
        if payload.len() < NONCE_BYTES.saturating_add(TAG_BYTES) {
            return Err(StorageError::Encryption(
                "credential ciphertext is too short".to_owned(),
            ));
        }
        let mut nonce_bytes = [0_u8; NONCE_BYTES];
        nonce_bytes.copy_from_slice(&payload[..NONCE_BYTES]);
        let nonce = XNonce::try_from(&nonce_bytes[..])
            .map_err(|_| StorageError::Encryption("invalid nonce length".to_owned()))?;
        // 原地解密：移除前缀 nonce 后把密文+tag 留在同一缓冲区，认证失败时
        // 直接丢弃，不额外分配明文 Vec。
        let body_len = payload.len().saturating_sub(NONCE_BYTES);
        payload.copy_within(NONCE_BYTES.., 0);
        payload.truncate(body_len);
        let cipher = XChaCha20Poly1305::new_from_slice(&self.key[..]).map_err(|_| {
            StorageError::Encryption("vault cipher initialization failed".to_owned())
        })?;
        cipher
            .decrypt_in_place(&nonce, aad.as_bytes(), &mut payload)
            .map_err(|_| {
                StorageError::Encryption(
                    "credential decryption failed: authentication error".to_owned(),
                )
            })?;
        String::from_utf8(payload).map_err(|_| {
            StorageError::Encryption("credential plaintext is not valid UTF-8".to_owned())
        })
    }

    /// 按表/列/行绑定 AAD 加密字段。
    ///
    /// # Errors
    ///
    /// 同 [`Self::encrypt`]。
    pub fn encrypt_field(
        &self,
        table: &str,
        column: &str,
        row_id: i64,
        plaintext: &str,
    ) -> Result<String, StorageError> {
        self.encrypt(plaintext, &Self::field_aad(table, column, row_id))
    }

    /// 按表/列/行绑定 AAD 解密字段。
    ///
    /// # Errors
    ///
    /// 同 [`Self::decrypt`]。
    pub fn decrypt_field(
        &self,
        table: &str,
        column: &str,
        row_id: i64,
        ciphertext: &str,
    ) -> Result<String, StorageError> {
        self.decrypt(ciphertext, &Self::field_aad(table, column, row_id))
    }
}

#[cfg(test)]
mod tests {
    use super::{CIPHERTEXT_PREFIX, CredentialVault};

    fn vault(seed: u8) -> CredentialVault {
        CredentialVault::from_master_key(&[seed; 32]).expect("test vault builds")
    }

    #[test]
    fn encrypts_with_versioned_prefix_and_random_nonce() {
        let vault = vault(1);
        let aad = CredentialVault::field_aad("site", "cookie", 7);
        let first = vault
            .encrypt("passkey=super-secret", &aad)
            .expect("encrypts");
        let second = vault
            .encrypt("passkey=super-secret", &aad)
            .expect("encrypts");
        assert!(first.starts_with(CIPHERTEXT_PREFIX));
        assert!(second.starts_with(CIPHERTEXT_PREFIX));
        assert_ne!(first, second, "random 24-byte nonce must change ciphertext");
        assert!(!first.contains("super-secret"));
        assert_eq_decrypt(&vault, &aad, &first, "passkey=super-secret");
        assert_eq!(
            CredentialVault::field_aad("site", "cookie", 7),
            "omnipilot:v1:site:cookie:7"
        );
    }

    fn assert_eq_decrypt(vault: &CredentialVault, aad: &str, ciphertext: &str, expected: &str) {
        assert_eq!(vault.decrypt(ciphertext, aad).expect("decrypts"), expected);
    }

    #[test]
    fn tampering_wrong_key_and_cross_row_swap_fail_closed() {
        let vault = vault(2);
        let other = super::tests::vault(3);
        let aad_row1 = CredentialVault::field_aad("site", "cookie", 1);
        let aad_row2 = CredentialVault::field_aad("site", "cookie", 2);
        let encrypted = vault.encrypt("row1-cookie", &aad_row1).expect("encrypts");

        let mut tampered = encrypted.clone().into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(tampered).expect("ASCII");
        assert!(vault.decrypt(&tampered, &aad_row1).is_err());
        let mut tampered_nonce = encrypted.clone().into_bytes();
        tampered_nonce[CIPHERTEXT_PREFIX.len()] = if tampered_nonce[CIPHERTEXT_PREFIX.len()] == b'A'
        {
            b'B'
        } else {
            b'A'
        };
        let tampered_nonce = String::from_utf8(tampered_nonce).expect("ASCII");
        assert!(vault.decrypt(&tampered_nonce, &aad_row1).is_err());
        assert!(
            vault
                .decrypt(
                    &encrypted,
                    &CredentialVault::field_aad("other", "cookie", 1)
                )
                .is_err()
        );

        assert!(other.decrypt(&encrypted, &aad_row1).is_err());
        assert!(vault.decrypt(&encrypted, &aad_row2).is_err());
        assert!(
            vault
                .decrypt(&encrypted, &CredentialVault::field_aad("site", "apikey", 1))
                .is_err()
        );
        assert!(vault.decrypt("plaintext-cookie", &aad_row1).is_err());
        assert!(vault.decrypt("enc:v1:not-base64!!", &aad_row1).is_err());
    }

    #[test]
    fn debug_never_prints_key_or_derived_bytes() {
        let vault = vault(0xAB);
        let rendered = format!("{vault:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("171"));
        assert!(!rendered.contains("ababab"));
    }

    #[test]
    fn rejects_short_master_key_and_supports_generation() {
        assert!(CredentialVault::from_master_key(b"short").is_err());
        let generated = CredentialVault::generate().expect("generate vault");
        let aad = CredentialVault::field_aad("downloader", "password", 42);
        let encrypted = generated
            .encrypt("future-phase-secret", &aad)
            .expect("encrypts");
        assert_eq!(
            generated.decrypt(&encrypted, &aad).expect("decrypts"),
            "future-phase-secret"
        );
    }

    #[test]
    fn empty_plaintext_round_trips() {
        let vault = vault(4);
        let aad = CredentialVault::field_aad("site", "token", 1);
        let encrypted = vault.encrypt("", &aad).expect("encrypts empty");
        assert!(encrypted.starts_with(CIPHERTEXT_PREFIX));
        assert_eq!(vault.decrypt(&encrypted, &aad).expect("decrypts empty"), "");
    }
}
