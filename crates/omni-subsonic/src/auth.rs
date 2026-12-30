//! Subsonic 认证：API Key、主登录password/隔离 app password、传统 MD5+salt。
//!
//! 三种方法严格互斥，任何混合/缺失/重复都以错误码 40 fail-closed。所有认证尝试都先经
//! `LoginThrottle::begin_attempt` 预留名额（RAII `AttemptGuard`）：成功 `clear()`，
//! 认证失败 `record_failure()`，内部错误或 future 被取消时由 `Drop` 释放名额。
//!
//! 传统 `t`/`s` 方法**只**校验 AEAD 解密出的隔离 `app_password`，绝不触碰用户主登录
//! password 哈希；`u`/`p` 方法可校验主登录哈希或隔离 app password。

use std::net::IpAddr;

use md5::{Digest, Md5};
use omni_storage::User;
use subtle::ConstantTimeEq;

use crate::SubsonicState;
use crate::error::ApiError;
use crate::params::Params;
use crate::util::{hex_lower, sha256_hex};

/// 用户名长度上限（字节）。
pub(crate) const MAX_USERNAME_BYTES: usize = 256;
/// 明文 password 参数长度上限（字节）。
pub(crate) const MAX_PASSWORD_BYTES: usize = 1024;
/// `enc:<hex>` 中十六进制字符串的最大长度。
pub(crate) const MAX_ENC_HEX_CHARS: usize = 512;
/// 传统认证 salt 长度上限（字节）。
pub(crate) const MAX_SALT_BYTES: usize = 256;
/// API Key 长度上限（字节）。
pub(crate) const MAX_API_KEY_BYTES: usize = 512;

/// 无凭据/匿名请求使用的固定限流键（不伪造 IP，也不与真实用户名冲突）。
const ANONYMOUS_THROTTLE_KEY: &str = "subsonic:anonymous";
/// 无隔离凭据/未知用户时用于等时虚拟 MD5 运算的固定假 password。
const DUMMY_APP_PASSWORD: &str = "omnipilot-subsonic-dummy-app-password";

/// 认证方法（已通过互斥性校验并完成 `enc:` 解码）。
///
/// 不派生 `Debug`：枚举持有明文password/API Key/令牌，避免被日志意外输出。
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum AuthMethod {
    /// `apiKey=<key>`。
    ApiKey {
        /// 原始 API Key（仅在内存中用于 SHA-256 摘要）。
        api_key: String,
    },
    /// `u=<username>&p=<plain|enc:hex>`。
    Password {
        /// 用户名（已 trim）。
        username: String,
        /// 解码后的password明文。
        password: String,
    },
    /// `u=<username>&t=<md5hex>&s=<salt>`。
    Legacy {
        /// 用户名（已 trim）。
        username: String,
        /// 小写 32 位十六进制 MD5 摘要。
        token: String,
        /// salt。
        salt: String,
    },
}

impl std::fmt::Debug for AuthMethod {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey { .. } => formatter.write_str("AuthMethod::ApiKey(<redacted>)"),
            Self::Password { username, .. } => formatter
                .debug_struct("AuthMethod::Password")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
            Self::Legacy { username, .. } => formatter
                .debug_struct("AuthMethod::Legacy")
                .field("username", username)
                .field("token", &"<redacted>")
                .field("salt", &"<redacted>")
                .finish(),
        }
    }
}

/// 认证执行结果（守卫结算由 [`authenticate`] 统一处理）。
enum AuthOutcome {
    /// 认证通过。
    Verified(User),
    /// 凭据无效（记一次失败）。
    Rejected,
    /// 内部错误（不计失败，释放名额）。
    Internal,
}

/// API Key 限流键：`apikey:<sha256 前 16 位十六进制>`，绝不使用原始 Key。
pub(crate) fn apikey_throttle_key(api_key: &str) -> String {
    let digest = sha256_hex(api_key.as_bytes());
    let prefix: String = digest.chars().take(16).collect();
    format!("apikey:{prefix}")
}

/// 选择本次认证尝试的限流键。
pub(crate) fn auth_throttle_key(params: &Params) -> String {
    if let Some(api_key) = params.first("apiKey") {
        return apikey_throttle_key(api_key);
    }
    if let Some(username) = params
        .first("u")
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return username.to_owned();
    }
    ANONYMOUS_THROTTLE_KEY.to_owned()
}

/// 恒定时间字符串比较（subtle）。
pub(crate) fn constant_time_eq(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

/// 十六进制解码（大小写均可）；奇数长度或非法字符返回 `Err`。
pub(crate) fn decode_hex(hex: &str) -> Result<Vec<u8>, ()> {
    let bytes = hex.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(());
    }
    let mut output = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_nibble(pair[0]).ok_or(())?;
        let low = hex_nibble(pair[1]).ok_or(())?;
        output.push((high << 4) | low);
    }
    Ok(output)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 解码 `p` 参数：`enc:<hex>` 安全解码为 UTF-8；否则按明文处理。
pub(crate) fn decode_password(raw: &str) -> Result<String, ()> {
    if raw.len() > MAX_PASSWORD_BYTES {
        return Err(());
    }
    if let Some(hex) = raw.strip_prefix("enc:") {
        if hex.len() > MAX_ENC_HEX_CHARS {
            return Err(());
        }
        let bytes = decode_hex(hex)?;
        String::from_utf8(bytes).map_err(|_| ())
    } else {
        Ok(raw.to_owned())
    }
}

/// 传统 Subsonic 认证摘要：`lowercase_hex(md5(app_password + salt))`。
pub(crate) fn md5_salted_hex(app_password: &str, salt: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(app_password.as_bytes());
    hasher.update(salt.as_bytes());
    let digest = hasher.finalize();
    hex_lower(digest.as_slice())
}

/// 校验认证参数形状并选择方法；任何冲突、缺失、重复、越界都返回 `Err(())`。
pub(crate) fn classify_auth(params: &Params) -> Result<AuthMethod, ()> {
    let api_present = params.has("apiKey");
    let u_present = params.has("u");
    let p_present = params.has("p");
    let t_present = params.has("t");
    let s_present = params.has("s");

    if api_present {
        if params.count("apiKey") != 1 || u_present || p_present || t_present || s_present {
            return Err(());
        }
        let api_key = params.first("apiKey").ok_or(())?;
        if api_key.is_empty() || api_key.len() > MAX_API_KEY_BYTES {
            return Err(());
        }
        return Ok(AuthMethod::ApiKey {
            api_key: api_key.to_owned(),
        });
    }

    if params.count("u") != 1 {
        return Err(());
    }
    let username = params.first("u").ok_or(())?.trim();
    if username.is_empty() || username.len() > MAX_USERNAME_BYTES {
        return Err(());
    }

    if p_present {
        if params.count("p") != 1 || t_present || s_present {
            return Err(());
        }
        let raw = params.first("p").ok_or(())?;
        let password = decode_password(raw)?;
        // 解码后为零字节（如 `p=` 或 `enc:`）立即拒绝；不 trim，空白password按原样处理。
        if password.is_empty() {
            return Err(());
        }
        return Ok(AuthMethod::Password {
            username: username.to_owned(),
            password,
        });
    }

    if t_present || s_present {
        if params.count("t") != 1 || params.count("s") != 1 {
            return Err(());
        }
        let token = params.first("t").ok_or(())?;
        let salt = params.first("s").ok_or(())?;
        if token.len() != 32 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(());
        }
        if salt.is_empty() || salt.len() > MAX_SALT_BYTES {
            return Err(());
        }
        return Ok(AuthMethod::Legacy {
            username: username.to_owned(),
            token: token.to_ascii_lowercase(),
            salt: salt.to_owned(),
        });
    }

    Err(())
}

/// 完整认证入口：预留限流名额 → 形状校验 → 凭据校验 → 结算守卫。
pub(crate) async fn authenticate(
    state: &SubsonicState,
    ip: IpAddr,
    params: &Params,
) -> Result<User, ApiError> {
    let throttle_key = auth_throttle_key(params);
    let guard = match state.login_throttle.begin_attempt(ip, &throttle_key) {
        Ok(guard) => guard,
        Err(retry_after) => return Err(ApiError::rate_limited(retry_after)),
    };
    let method = match classify_auth(params) {
        Ok(method) => method,
        Err(()) => {
            guard.record_failure();
            return Err(ApiError::wrong_credentials());
        }
    };
    match verify_method(state, &method).await {
        AuthOutcome::Verified(user) => {
            guard.clear();
            Ok(user)
        }
        AuthOutcome::Rejected => {
            guard.record_failure();
            Err(ApiError::wrong_credentials())
        }
        // 守卫未结算即被 Drop：释放名额，不增加失败计数。
        AuthOutcome::Internal => Err(ApiError::internal()),
    }
}

async fn verify_method(state: &SubsonicState, method: &AuthMethod) -> AuthOutcome {
    match method {
        AuthMethod::ApiKey { api_key } => {
            let digest = sha256_hex(api_key.as_bytes());
            let user_id = match state
                .credentials
                .find_user_id_by_api_key_hash(&digest)
                .await
            {
                Ok(Some(user_id)) => user_id,
                Ok(None) => return AuthOutcome::Rejected,
                Err(_) => return AuthOutcome::Internal,
            };
            match state.users.get_by_id(user_id).await {
                // OTP 账号与 Emby / ABS / 主登录保持一致：禁止仅凭password绕过第二因素。
                Ok(Some(user)) if user.is_active && !user.is_otp => AuthOutcome::Verified(user),
                Ok(_) => AuthOutcome::Rejected,
                Err(_) => AuthOutcome::Internal,
            }
        }
        AuthMethod::Password { username, password } => {
            verify_password(state, username, password).await
        }
        AuthMethod::Legacy {
            username,
            token,
            salt,
        } => verify_legacy(state, username, token, salt).await,
    }
}

async fn verify_password(state: &SubsonicState, username: &str, password: &str) -> AuthOutcome {
    let user = match state.users.get_by_name(username).await {
        Ok(Some(user)) if user.is_active => user,
        Ok(_) => return dummy_rejected(state, password).await,
        Err(_) => return AuthOutcome::Internal,
    };

    let mut verified = false;
    let mut argon2_performed = false;
    if let Some(hash) = user.hashed_password.clone() {
        argon2_performed = true;
        match state.auth.verify_password(password.to_owned(), hash).await {
            // OTP 账号拒绝主登录password直通（与 Emby / ABS / 主登录一致）。
            Ok(ok) => verified = ok && !user.is_otp,
            Err(_) => return AuthOutcome::Internal,
        }
    }
    if !verified && !user.is_otp {
        match state.credentials.get_decrypted_app_password(user.id).await {
            Ok(Some(app_password)) => {
                if constant_time_eq(password, &app_password) {
                    verified = true;
                }
            }
            Ok(None) => {}
            Err(_) => return AuthOutcome::Internal,
        }
    }
    if verified {
        return AuthOutcome::Verified(user);
    }
    // 未执行过 Argon2（用户无主password哈希）时补一次虚拟校验，避免用户枚举计时差异。
    if !argon2_performed && state.auth.dummy_verify(password.to_owned()).await.is_err() {
        return AuthOutcome::Internal;
    }
    AuthOutcome::Rejected
}

async fn dummy_rejected(state: &SubsonicState, password: &str) -> AuthOutcome {
    match state.auth.dummy_verify(password.to_owned()).await {
        Ok(()) => AuthOutcome::Rejected,
        Err(_) => AuthOutcome::Internal,
    }
}

async fn verify_legacy(
    state: &SubsonicState,
    username: &str,
    token: &str,
    salt: &str,
) -> AuthOutcome {
    let user = match state.users.get_by_name(username).await {
        Ok(Some(user)) if user.is_active && !user.is_otp => user,
        Ok(_) => {
            dummy_legacy(token, salt);
            return AuthOutcome::Rejected;
        }
        Err(_) => return AuthOutcome::Internal,
    };
    let app_password = match state.credentials.get_decrypted_app_password(user.id).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            dummy_legacy(token, salt);
            return AuthOutcome::Rejected;
        }
        Err(_) => return AuthOutcome::Internal,
    };
    let expected = md5_salted_hex(&app_password, salt);
    if constant_time_eq(&expected, token) {
        AuthOutcome::Verified(user)
    } else {
        AuthOutcome::Rejected
    }
}

/// 未知用户/未配置隔离凭据时的等时虚拟 MD5 运算（结果必然失败）。
fn dummy_legacy(token: &str, salt: &str) {
    let expected = md5_salted_hex(DUMMY_APP_PASSWORD, salt);
    let _ = constant_time_eq(&expected, token);
}

#[cfg(test)]
mod tests {
    use super::{
        ANONYMOUS_THROTTLE_KEY, AuthMethod, apikey_throttle_key, auth_throttle_key, classify_auth,
        constant_time_eq, decode_hex, decode_password, md5_salted_hex,
    };
    use crate::params::Params;

    fn params(pairs: &[(&str, &str)]) -> Params {
        Params::from_pairs(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn decode_hex_accepts_valid_hex_and_rejects_bad_input() {
        assert_eq!(decode_hex("616263").ok(), Some(b"abc".to_vec()));
        assert_eq!(decode_hex("00FF").ok(), Some(vec![0x00, 0xff]));
        assert_eq!(decode_hex("").ok(), Some(Vec::new()));
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zz").is_err());
        assert!(decode_hex("0g").is_err());
        assert!(decode_hex("éé").is_err());
    }

    #[test]
    fn decode_password_handles_plain_and_enc() {
        assert_eq!(decode_password("secret").ok(), Some("secret".to_owned()));
        assert_eq!(
            decode_password("enc:736563726574").ok(),
            Some("secret".to_owned())
        );
        assert!(decode_password("enc:6").is_err());
        assert!(decode_password("enc:zz").is_err());
        assert!(decode_password("enc:ff").is_err());
        let too_long = format!("enc:{}", "61".repeat(257));
        assert!(decode_password(&too_long).is_err());
        let longest = format!("enc:{}", "61".repeat(256));
        assert_eq!(
            decode_password(&longest).ok().map(|value| value.len()),
            Some(256)
        );
        assert!(decode_password(&"a".repeat(1025)).is_err());
    }

    #[test]
    fn md5_salted_matches_known_vectors() {
        assert_eq!(
            md5_salted_hex("abc", ""),
            concat!("90015098", "3cd24fb0", "d6963f7d", "28e17f72")
        );
        assert_eq!(
            md5_salted_hex("app-pass", "salt123"),
            "2776928dff5cf7a0981f6659a39da59d"
        );
    }

    #[test]
    fn constant_time_eq_compares_equality() {
        assert!(constant_time_eq("same", "same"));
        assert!(!constant_time_eq("same", "diff"));
        assert!(!constant_time_eq("short", "longer"));
    }

    #[test]
    fn apikey_throttle_key_never_contains_the_raw_key() {
        let key = "opsub_supersecretvalue";
        let throttle = apikey_throttle_key(key);
        assert!(throttle.starts_with("apikey:"));
        assert_eq!(throttle.len(), "apikey:".len() + 16);
        assert!(!throttle.contains(key));
        assert_eq_hex(&throttle["apikey:".len()..]);
        assert_eq!(throttle, apikey_throttle_key(key));
    }

    fn assert_eq_hex(text: &str) {
        assert!(text.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn throttle_key_prefers_apikey_then_username_then_anonymous() {
        let api = params(&[("apiKey", "opsub_secret"), ("u", "alice")]);
        let key = auth_throttle_key(&api);
        assert!(key.starts_with("apikey:"));
        assert!(!key.contains("opsub_secret"));
        assert_eq!(auth_throttle_key(&params(&[("u", " alice ")])), "alice");
        assert_eq!(auth_throttle_key(&params(&[])), ANONYMOUS_THROTTLE_KEY);
    }

    #[test]
    fn api_key_method_is_exclusive() {
        assert_eq!(
            classify_auth(&params(&[("apiKey", "opsub_key")])).ok(),
            Some(AuthMethod::ApiKey {
                api_key: "opsub_key".to_owned()
            })
        );
        for conflicting in [
            vec![("apiKey", "k"), ("u", "alice")],
            vec![("apiKey", "k"), ("p", "pw")],
            vec![("apiKey", "k"), ("t", "00"), ("s", "salt")],
            vec![("apiKey", "k"), ("apiKey", "k2")],
            vec![("apiKey", "")],
        ] {
            assert!(classify_auth(&params(&conflicting)).is_err());
        }
    }

    #[test]
    fn empty_decoded_password_is_rejected() {
        for raw in ["", "enc:"] {
            assert!(
                classify_auth(&params(&[("u", "alice"), ("p", raw)])).is_err(),
                "empty password must be rejected: raw={raw:?}"
            );
        }
        // 解码后非空的 enc: 形式仍然接受。
        assert_eq!(
            classify_auth(&params(&[("u", "alice"), ("p", "enc:616263")])).ok(),
            Some(AuthMethod::Password {
                username: "alice".to_owned(),
                password: "abc".to_owned(),
            })
        );
        // “空”定义为零字节：空白password不做 trim，仍按原样接受。
        assert_eq!(
            classify_auth(&params(&[("u", "alice"), ("p", "   ")])).ok(),
            Some(AuthMethod::Password {
                username: "alice".to_owned(),
                password: "   ".to_owned(),
            })
        );
    }

    #[test]
    fn password_method_accepts_plain_and_enc_and_rejects_mixing() {
        assert_eq!(
            classify_auth(&params(&[("u", "alice"), ("p", "pw")])).ok(),
            Some(AuthMethod::Password {
                username: "alice".to_owned(),
                password: "pw".to_owned(),
            })
        );
        assert_eq!(
            classify_auth(&params(&[("u", "alice"), ("p", "enc:7077")])).ok(),
            Some(AuthMethod::Password {
                username: "alice".to_owned(),
                password: "pw".to_owned(),
            })
        );
        for conflicting in [
            vec![("u", "alice"), ("p", "pw"), ("t", "00"), ("s", "salt")],
            vec![("u", "alice"), ("p", "pw"), ("s", "salt")],
            vec![("u", "alice"), ("p", "pw"), ("p", "pw2")],
            vec![("u", "alice"), ("u", "bob"), ("p", "pw")],
            vec![("p", "pw")],
            vec![("u", ""), ("p", "pw")],
            vec![("u", "alice"), ("p", "enc:zz")],
        ] {
            assert!(classify_auth(&params(&conflicting)).is_err());
        }
    }

    #[test]
    fn legacy_method_requires_t_and_s_and_bounds_them() {
        let token = md5_salted_hex("dummy-app", "salt");
        assert_eq!(token.len(), 32);
        assert_eq!(
            classify_auth(&params(&[
                ("u", "alice"),
                ("t", token.as_str()),
                ("s", "salt")
            ]))
            .ok(),
            Some(AuthMethod::Legacy {
                username: "alice".to_owned(),
                token: token.to_owned(),
                salt: "salt".to_owned(),
            })
        );
        let upper = token.to_ascii_uppercase();
        let method = classify_auth(&params(&[("u", "alice"), ("t", &upper), ("s", "salt")]));
        assert!(
            matches!(method, Ok(AuthMethod::Legacy { token: ref value, .. }) if value == &token)
        );
        for conflicting in [
            vec![("u", "alice"), ("t", token.as_str())],
            vec![("u", "alice"), ("s", "salt")],
            vec![("u", "alice"), ("t", "short"), ("s", "salt")],
            vec![("u", "alice"), ("t", token.as_str()), ("s", "")],
            vec![("t", token.as_str()), ("s", "salt")],
            vec![("u", "alice")],
            vec![],
        ] {
            assert!(classify_auth(&params(&conflicting)).is_err());
        }
        let long_salt = "s".repeat(257);
        assert!(
            classify_auth(&params(&[
                ("u", "alice"),
                ("t", token.as_str()),
                ("s", &long_salt)
            ]))
            .is_err()
        );
    }
}
