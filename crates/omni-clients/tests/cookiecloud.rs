//! CookieCloud 兼容向量、加解密健壮性、Cookie 归组过滤与凭据脱敏测试。

mod support;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use omni_clients::{
    ClientError, CookieCloudClient, CookieCloudConfig, CookieCloudSync, HttpClient,
    decrypt_cookiecloud, decrypt_salted, derive_cookiecloud_key, encrypt_cookiecloud,
    extract_cookie_map,
};
use serde_json::json;
use support::{MockResponse, MockServer};

/// 固定向量由 OpenSSL 4.1.0 生成并回验：
/// `openssl enc -aes-256-cbc -md md5 -pass pass:<key> -base64 -A`（输出自带 `Salted__`
/// 头与随机盐 `04ff67ba8d590f54`；`openssl enc -d ...` 回验得到同样的明文）。
/// uuid = "vector-uuid-0001"，密码 = "vector-password"，
/// key = md5("{uuid}-{password}") 十六进制前 16 位 = "c657d82b7d23d894"。
const VECTOR_UUID: &str = "vector-uuid-0001";
const VECTOR_PASSWORD: &str = "vector-password";
const VECTOR_KEY: &str = "c657d82b7d23d894";
const VECTOR_PLAINTEXT: &str = r#"{"cookie_data":{"example.com":[{"domain":".example.com","name":"sid","value":"abc123","expirationDate":4102444800}]}}"#;
const VECTOR_ENCRYPTED: &str = "U2FsdGVkX18E/2e6jVkPVEzAPg9mTxBIhQa4OF42T6IbPdhc8l+fsG6T6EEgWfUkkD/WMeHimMKRuK/a7RKrfCTU/356v4L3ELjN5mFw3WrqwBbPgCXGpxuLhwtCboEPXAYY3R7yR1HXY1GpIJ2SsUXQy+2kRV7HSm7L27GbgdP9NG3FP5VOjcPHKdE7N/gN";

#[test]
fn fixed_openssl_vector_decrypts() {
    assert_eq!(
        derive_cookiecloud_key(VECTOR_UUID, VECTOR_PASSWORD),
        VECTOR_KEY
    );
    let plaintext = decrypt_cookiecloud(VECTOR_ENCRYPTED, VECTOR_UUID, VECTOR_PASSWORD)
        .expect("openssl vector decrypts");
    assert_eq!(
        String::from_utf8(plaintext).expect("vector plaintext is utf-8"),
        VECTOR_PLAINTEXT
    );
    let again = decrypt_salted(VECTOR_ENCRYPTED, VECTOR_KEY.as_bytes())
        .expect("derived key decrypts salted payload");
    assert_eq!(
        String::from_utf8(again).expect("vector plaintext is utf-8"),
        VECTOR_PLAINTEXT
    );
}

#[test]
fn encrypt_roundtrips_for_various_lengths() {
    let passphrase = derive_cookiecloud_key("uuid-roundtrip", "pass-roundtrip");
    let salt = [1_u8, 2, 3, 4, 5, 6, 7, 8];
    for plaintext in [
        &b""[..],
        b"a",
        b"0123456789abcdef",
        b"0123456789abcdefg",
        "中文 cookie".as_bytes(),
    ] {
        let encrypted = encrypt_cookiecloud(plaintext, passphrase.as_bytes(), salt);
        let decrypted =
            decrypt_salted(&encrypted, passphrase.as_bytes()).expect("roundtrip decrypts");
        assert_eq!(decrypted, plaintext);
    }
}

#[test]
fn wrong_password_is_rejected() {
    let encrypted = encrypt_cookiecloud(b"secret payload", b"correct horse", [9; 8]);
    let error = decrypt_salted(&encrypted, b"wrong horse").expect_err("wrong password must fail");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
    let error = decrypt_cookiecloud(VECTOR_ENCRYPTED, VECTOR_UUID, "wrong-password")
        .expect_err("wrong cookiecloud password must fail");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
}

#[test]
fn malformed_payloads_are_rejected_without_panicking() {
    let passphrase = b"malformed-pass";
    assert!(decrypt_salted("", passphrase).is_err());
    assert!(decrypt_salted("   ", passphrase).is_err());
    assert!(decrypt_salted("not base64 !!!", passphrase).is_err());
    // 合法 base64 但缺少 Salted__ 前缀。
    assert!(decrypt_salted(&STANDARD.encode(b"hello world"), passphrase).is_err());
    // 只有前缀。
    assert!(decrypt_salted(&STANDARD.encode(b"Salted__"), passphrase).is_err());
    let mut short = b"Salted__".to_vec();
    short.extend_from_slice(&[0_u8; 8]);
    // 前缀 + 盐，但没有密文块。
    assert!(decrypt_salted(&STANDARD.encode(&short), passphrase).is_err());
    // 密文长度不是 16 的倍数。
    let mut ragged = short.clone();
    ragged.extend_from_slice(&[0_u8; 17]);
    assert!(decrypt_salted(&STANDARD.encode(&ragged), passphrase).is_err());
    // 一个全零密文块解出的填充非法。
    let mut zero_block = short;
    zero_block.extend_from_slice(&[0_u8; 16]);
    assert!(decrypt_salted(&STANDARD.encode(&zero_block), passphrase).is_err());
    // 篡改有效密文的最后一个字节 → PKCS#7 填充非法。
    let valid = encrypt_cookiecloud(b"padding check", passphrase, [7; 8]);
    let mut raw = STANDARD.decode(valid).expect("valid base64");
    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    let error = decrypt_salted(&STANDARD.encode(&raw), passphrase)
        .expect_err("corrupted padding must be rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
}

#[test]
fn config_debug_redacts_key_and_password() {
    let config = CookieCloudConfig {
        host: "http://cookiecloud.invalid".to_owned(),
        key: "SECRET_KEY_VALUE".to_owned(),
        password: "SECRET_PASSWORD_VALUE".to_owned(),
        blacklist: vec!["ads.example.com".to_owned()],
    };
    let debug = format!("{config:?}");
    assert!(!debug.contains("SECRET_KEY_VALUE"), "{debug}");
    assert!(!debug.contains("SECRET_PASSWORD_VALUE"), "{debug}");
    assert!(debug.contains("[REDACTED]"), "{debug}");
    assert!(debug.contains("ads.example.com"), "{debug}");
}

#[test]
fn extract_cookie_map_groups_folds_domains_and_filters() {
    let payload = json!({
        "cookie_data": {
            "www.example.com": [
                {"domain": ".WWW.Example.com.", "name": "sid", "value": "abc", "expirationDate": 2000.0},
                {"domain": "www.example.com", "name": "CookieAutoDeleteBrowsingDataCleanup", "value": "1"},
                {"domain": "www.example.com", "name": "expired", "value": "old", "expirationDate": 999.0},
                {"domain": "www.example.com", "name": "expires_str", "value": "old", "expires": "998"},
                {"domain": "www.example.com", "name": "session", "value": "keep"}
            ],
            "cdn.onlycf.org": [
                {"domain": ".cdn.onlycf.org", "name": "cf_clearance", "value": "token"}
            ],
            "mixed.example.net": [
                {"domain": "mixed.example.net", "name": "cf_clearance", "value": "token"},
                {"domain": "mixed.example.net", "name": "uid", "value": "7"}
            ],
            "nodomain.example.io": [
                {"name": "hostonly", "value": "v"}
            ]
        }
    });
    let sync =
        extract_cookie_map(payload.to_string().as_bytes(), &[], 1000).expect("extract succeeds");
    // www.example.com 折叠为 example.com；mixed.example.net 折叠为 example.net。
    assert_eq!(
        sync.cookies.get("example.com").map(String::as_str),
        Some("sid=abc; session=keep")
    );
    assert_eq!(
        sync.cookies.get("example.net").map(String::as_str),
        Some("cf_clearance=token; uid=7")
    );
    assert_eq!(
        sync.cookies.get("example.io").map(String::as_str),
        Some("hostonly=v")
    );
    // 整组只有 cf_clearance 的 cdn.onlycf.org 折叠为 onlycf.org 后被丢弃。
    assert!(!sync.cookies.contains_key("onlycf.org"));
    assert_eq!(sync.skipped_expired, 2);
    assert_eq!(sync.skipped_blacklisted, 0);
    assert_eq!(sync.skipped_cloudflare, 1);
    assert_eq!(sync.cookies.len(), 3);
}

#[test]
fn extract_cookie_map_folds_www_and_respects_second_level_public_suffixes() {
    let payload = json!({
        "cookie_data": {
            "www.example.co.uk": [
                {"domain": "www.example.co.uk", "name": "sid", "value": "uk1"}
            ],
            "sub.www.example.co.uk": [
                {"domain": "sub.www.example.co.uk", "name": "sub", "value": "uk2"}
            ],
            "example.co.uk": [
                {"domain": "example.co.uk", "name": "base", "value": "uk3"}
            ],
            "www.example.com.au": [
                {"domain": "www.example.com.au", "name": "sid", "value": "au1"}
            ],
            "www.example.com": [
                {"domain": "www.example.com", "name": "sid", "value": "com1"}
            ]
        }
    });
    let sync =
        extract_cookie_map(payload.to_string().as_bytes(), &[], 1000).expect("extract succeeds");
    assert_eq!(
        sync.cookies.get("example.co.uk").map(String::as_str),
        Some("base=uk3; sub=uk2; sid=uk1")
    );
    assert_eq!(
        sync.cookies.get("example.com.au").map(String::as_str),
        Some("sid=au1")
    );
    assert_eq!(
        sync.cookies.get("example.com").map(String::as_str),
        Some("sid=com1")
    );
    assert!(!sync.cookies.contains_key("co.uk"));
    assert!(!sync.cookies.contains_key("com.au"));
    assert_eq!(sync.cookies.len(), 3);
}

#[test]
fn extract_cookie_map_blacklist_counts_but_keeps_cookies() {
    let payload = json!({
        "cookie_data": {
            "ads.example.com": [
                {"domain": ".ads.example.com", "name": "ad", "value": "x"}
            ],
            "sub.ads.example.com": [
                {"domain": "sub.ads.example.com", "name": "sub", "value": "y"}
            ],
            "notads.example.com": [
                {"domain": "notads.example.com", "name": "na", "value": "z"}
            ]
        }
    });
    let blacklist = vec!["ads.example.com".to_owned()];
    let sync = extract_cookie_map(payload.to_string().as_bytes(), &blacklist, 1000)
        .expect("extract succeeds");
    // 黑名单只计数（精确相等 + `.entry` 后缀），Cookie 仍保留在归组结果中。
    assert_eq!(sync.skipped_blacklisted, 2);
    assert_eq!(
        sync.cookies.get("example.com").map(String::as_str),
        Some("ad=x; na=z")
    );
    assert_eq!(
        sync.cookies.get("sub.ads.example.com").map(String::as_str),
        Some("sub=y")
    );
    // notads.example.com 含子串 ads.example.com 但不是相等/后缀，不算命中。
    assert_eq!(sync.cookies.len(), 2);
    assert_eq!(sync.skipped_expired, 0);
}

#[test]
fn extract_cookie_map_normalizes_millisecond_expiry() {
    let payload = json!({
        "cookie_data": {
            "example.com": [
                {"domain": "example.com", "name": "ms_future", "value": "1", "expirationDate": 4102444800000.0_f64},
                {"domain": "example.com", "name": "ms_expires_future", "value": "2", "expires": 4102444800000_i64},
                {"domain": "example.com", "name": "ms_past", "value": "3", "expirationDate": 1_000_000_001_000_i64},
                {"domain": "example.com", "name": "sec_future", "value": "4", "expirationDate": 4102444800_i64},
                {"domain": "example.com", "name": "sec_past", "value": "5", "expires": "1000"}
            ]
        }
    });
    let sync = extract_cookie_map(payload.to_string().as_bytes(), &[], 2_000_000_000)
        .expect("extract succeeds");
    // 毫秒时间戳（> 1e12）折算为秒后再与 now 比较；秒级时间戳保持原样。
    assert_eq!(
        sync.cookies.get("example.com").map(String::as_str),
        Some("ms_future=1; ms_expires_future=2; sec_future=4")
    );
    assert_eq!(sync.skipped_expired, 2);
}

#[test]
fn extract_accepts_root_map_without_cookie_data_wrapper() {
    let payload = json!({
        "example.com": [
            {"domain": "example.com", "name": "sid", "value": "1", "expires": 5000}
        ]
    });
    let sync = extract_cookie_map(payload.to_string().as_bytes(), &[], 1000)
        .expect("root map is accepted");
    assert_eq!(
        sync.cookies.get("example.com").map(String::as_str),
        Some("sid=1")
    );
}

#[test]
fn extract_rejects_invalid_json_and_non_objects() {
    assert!(matches!(
        extract_cookie_map(b"not json", &[], 0),
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        extract_cookie_map(b"[1,2,3]", &[], 0),
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        extract_cookie_map(&[0xff_u8, 0xfe, 0xfd], &[], 0),
        Err(ClientError::InvalidResponse(_))
    ));
}

fn fetch_config(host: String, uuid: &str, password: &str) -> CookieCloudConfig {
    CookieCloudConfig {
        host,
        key: uuid.to_owned(),
        password: password.to_owned(),
        blacklist: vec![],
    }
}

#[tokio::test]
async fn fetch_decrypts_and_extracts_cookies() {
    let uuid = "fetch-uuid-0001";
    let password = "fetch-password-0001";
    let plaintext = json!({
        "cookie_data": {
            "example.com": [
                {"domain": ".example.com", "name": "sid", "value": "abc", "expirationDate": 4102444800_i64},
                {"domain": ".example.com", "name": "gone", "value": "old", "expirationDate": 10}
            ]
        }
    })
    .to_string();
    let key = derive_cookiecloud_key(uuid, password);
    let encrypted = encrypt_cookiecloud(plaintext.as_bytes(), key.as_bytes(), [3; 8]);
    let body = json!({ "encrypted": encrypted }).to_string();
    let server = MockServer::start(move |_| {
        MockResponse::text(200, &body).header("Content-Type", "application/json")
    })
    .await;
    let client = CookieCloudClient::new(HttpClient::new(4, 2).expect("http client builds"));
    let config = fetch_config(server.base_url(), uuid, password);
    let sync = client.fetch(&config, 1000).await.expect("fetch succeeds");
    assert_eq!(
        sync.cookies.get("example.com").map(String::as_str),
        Some("sid=abc")
    );
    assert_eq!(sync.skipped_expired, 1);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, format!("/get/{uuid}"));
}

#[tokio::test]
async fn fetch_errors_redact_key_and_password() {
    let uuid = "fetch-uuid-0002";
    let password = "{{SECRET_7xqv7n4k}}";
    let body = format!("upstream failed for {uuid} and {password}");
    let server = MockServer::start(move |_| MockResponse::text(500, &body)).await;
    let client = CookieCloudClient::new(HttpClient::new(4, 2).expect("http client builds"));
    let config = fetch_config(server.base_url(), uuid, password);
    let error = client.fetch(&config, 0).await.expect_err("500 is an error");
    let text = error.to_string();
    assert!(!text.contains(uuid), "leaked key: {text}");
    assert!(!text.contains(password), "leaked password: {text}");
    assert!(text.contains("[REDACTED]"), "not redacted: {text}");

    // 非法 host（带凭据）也不得回显。
    let bad = fetch_config(
        "ftp://user:SECRET_HOST_PASSWORD@example.com".to_owned(),
        uuid,
        password,
    );
    let error = client
        .fetch(&bad, 0)
        .await
        .expect_err("ftp host is rejected");
    assert!(matches!(error, ClientError::Config(_)), "{error:?}");
    assert!(!error.to_string().contains("SECRET_HOST_PASSWORD"));
}

#[tokio::test]
async fn fetch_rejects_missing_or_malformed_encrypted_payload() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/get/bad" => MockResponse::text(200, r#"{"encrypted":"%%%not-base64%%%"}"#),
        "/get/empty" => MockResponse::text(200, r#"{"cookie_data":{}}"#),
        "/get/badjson" => MockResponse::text(200, "not json at all"),
        _ => MockResponse::text(404, "missing"),
    })
    .await;
    let client = CookieCloudClient::new(HttpClient::new(4, 2).expect("http client builds"));
    for (key, expected) in [
        ("bad", "base64"),
        ("empty", "encrypted"),
        ("badjson", "json"),
    ] {
        let config = fetch_config(server.base_url(), key, "pw");
        let error = client
            .fetch(&config, 0)
            .await
            .expect_err("malformed payload is rejected");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error for {key}: {error:?}"
        );
        assert!(
            error.to_string().contains(expected),
            "unexpected message for {key}: {error}"
        );
    }
}

#[test]
fn sync_debug_redacts_cookie_values() {
    let mut cookies = std::collections::HashMap::new();
    cookies.insert(
        "example.com".to_owned(),
        "sid=SECRET_COOKIE_VALUE".to_owned(),
    );
    let sync = CookieCloudSync {
        cookies,
        skipped_expired: 1,
        skipped_blacklisted: 2,
        skipped_cloudflare: 3,
    };
    let rendered = format!("{sync:?}");
    assert!(
        !rendered.contains("SECRET_COOKIE_VALUE"),
        "debug leaked cookie: {rendered}"
    );
    assert!(
        rendered.contains("[REDACTED]"),
        "debug not redacted: {rendered}"
    );
    assert!(
        rendered.contains("domain_count"),
        "debug missing count: {rendered}"
    );
}

#[tokio::test]
async fn cookiecloud_status_error_redacts_secrets_crossing_truncation_boundary() {
    let uuid = "boundary-uuid-0123456789";
    let password = "BOUNDARY-PASSWORD-9876543210";
    let body = format!("{} {} {} tail", "x".repeat(240), password, uuid);
    let server = MockServer::start(move |_| MockResponse::text(500, &body)).await;
    let client = CookieCloudClient::new(HttpClient::new(4, 2).expect("http client builds"));
    let config = fetch_config(server.base_url(), uuid, password);
    let error = client.fetch(&config, 0).await.expect_err("500 is an error");
    let display = error.to_string();
    let debug = format!("{error:?}");
    for text in [&display, &debug] {
        assert!(!text.contains(uuid), "cookiecloud key leaked: {text}");
        assert!(
            !text.contains(password),
            "cookiecloud password leaked: {text}"
        );
        assert!(
            !text.contains("BOUNDARY-PASSWORD"),
            "cookiecloud password prefix leaked: {text}"
        );
        assert!(
            text.contains("[REDACTED]"),
            "cookiecloud error not redacted: {text}"
        );
    }
}
