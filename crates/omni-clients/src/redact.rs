//! 脱敏与日志安全辅助函数。

const SECRET_QUERY_KEYS: [&str; 28] = [
    "api_key=",
    "api_key%3d",
    "apikey=",
    "apikey%3d",
    "access_token=",
    "access_token%3d",
    "token=",
    "token%3d",
    "authorization=",
    "authorization%3d",
    "authorization:",
    "passkey=",
    "passkey%3d",
    "password=",
    "password%3d",
    "secret=",
    "secret%3d",
    "authkey=",
    "authkey%3d",
    "\"api_key\":",
    "\"apikey\":",
    "\"access_token\":",
    "\"token\":",
    "\"authorization\":",
    "\"passkey\":",
    "\"password\":",
    "\"secret\":",
    "\"authkey\":",
];

/// 把敏感 `Option<String>` 渲染为 `Some("[REDACTED]")` / `None`，供 Debug 实现使用。
pub(crate) fn redacted_secret(value: &Option<String>) -> Option<&'static str> {
    value.as_ref().map(|_| "[REDACTED]")
}

/// 日志安全：转义换行与制表符，其它控制字符替换为空格，避免日志注入。
pub(crate) fn sanitize_for_log(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\r' => output.push_str("\\r"),
            '\n' => output.push_str("\\n"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => output.push(' '),
            character => output.push(character),
        }
    }
    output
}

/// 对实际配置的凭据做精确脱敏：同时替换原始值、URL 编码值（含 `%XX` 大小写
/// 两种形式）。用于响应体未带 `api_key=` 参数名、但仍回显密钥的场景。
pub(crate) fn redact_exact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut variants: Vec<String> = Vec::new();
    for secret in secrets {
        let trimmed = secret.trim();
        // 少于 4 字节的串（单字符/短数字）不做全文替换，避免错误体被放大或误伤正常文本。
        if trimmed.len() < 4 {
            continue;
        }
        let encoded: String = url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
        let space_percent = encoded.replace('+', "%20");
        for variant in [
            trimmed.to_owned(),
            encoded.clone(),
            lowercase_percent_hex(&encoded),
            encoded.to_ascii_lowercase(),
            space_percent.clone(),
            lowercase_percent_hex(&space_percent),
            space_percent.to_ascii_lowercase(),
        ] {
            if !variant.is_empty() && !variants.contains(&variant) {
                variants.push(variant);
            }
        }
    }
    variants.sort_by_key(|variant| std::cmp::Reverse(variant.len()));
    let mut output = text.to_owned();
    for secret in variants {
        if output.contains(&secret) {
            output = output.replace(&secret, "[REDACTED]");
        }
    }
    output
}

fn lowercase_percent_hex(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0_usize;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            output.push('%');
            output.push(char::from(bytes[index + 1]).to_ascii_lowercase());
            output.push(char::from(bytes[index + 2]).to_ascii_lowercase());
            index += 3;
        } else {
            output.push(char::from(bytes[index]));
            index += 1;
        }
    }
    output
}

/// 从任意文本（错误信息、响应体摘要）中抹掉常见凭据参数的值。
///
/// 例：`...?api_key=SECRET&language=zh-CN` → `...?api_key=[REDACTED]&language=zh-CN`。
pub(crate) fn redact_secrets_in_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0_usize;
    let mut search = 0_usize;

    loop {
        let Some((position, needle_len)) = find_next_secret_key(bytes, search) else {
            output.push_str(&text[cursor..]);
            break;
        };

        let mut value_start = position + needle_len;
        output.push_str(&text[cursor..value_start]);
        while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        // `authorization: Bearer <token>`：连同 Bearer 前缀一起跳过。
        if bytes[value_start..].len() >= b"bearer ".len()
            && bytes[value_start..value_start + b"bearer ".len()].eq_ignore_ascii_case(b"bearer ")
        {
            value_start += b"bearer ".len();
            while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
                value_start += 1;
            }
        }
        let mut value_end = value_start;
        if value_start < bytes.len() && matches!(bytes[value_start], b'"' | b'\'') {
            // JSON / 引号包裹的值：一直吞到配对的结束引号（支持反斜杠转义）。
            let quote = bytes[value_start];
            value_end = value_start + 1;
            while value_end < bytes.len() {
                if bytes[value_end] == b'\\' {
                    value_end = (value_end + 2).min(bytes.len());
                    continue;
                }
                if bytes[value_end] == quote {
                    value_end += 1;
                    break;
                }
                value_end += 1;
            }
        } else {
            while value_end < bytes.len() && !is_secret_delimiter(bytes[value_end]) {
                value_end += 1;
            }
        }
        output.push_str("[REDACTED]");
        cursor = value_end;
        if cursor >= bytes.len() {
            break;
        }
        search = cursor;
    }
    output
}

/// 在 `bytes[pos..]` 处匹配任一凭据参数名，返回命中的 needle 长度。
///
/// 首字节过滤后按原数组顺序逐项做 ASCII 大小写不敏感比较，保证与旧实现
/// “同一位置取数组中第一个 needle”的语义一致；整体扫描为单遍 O(n)。
fn secret_needle_len_at(bytes: &[u8], pos: usize) -> Option<usize> {
    let first = bytes[pos].to_ascii_lowercase();
    if !matches!(first, b'a' | b't' | b'p' | b's' | b'"') {
        return None;
    }
    for needle in SECRET_QUERY_KEYS {
        let needle_bytes = needle.as_bytes();
        if needle_bytes[0] != first || bytes.len() - pos < needle_bytes.len() {
            continue;
        }
        if bytes[pos..pos + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes) {
            return Some(needle_bytes.len());
        }
    }
    None
}

fn find_next_secret_key(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut position = from;
    while position < bytes.len() {
        if let Some(len) = secret_needle_len_at(bytes, position) {
            return Some((position, len));
        }
        position += 1;
    }
    None
}

fn is_secret_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'&' | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'}'
            | b','
            | b';'
            | b']'
            | b'<'
            | b'>'
            | b'#'
            | b')'
    )
}

#[cfg(test)]
mod tests {
    use super::{redact_exact_secrets, redact_secrets_in_text, sanitize_for_log};

    #[test]
    fn redacts_query_parameters_in_text() {
        let redacted = redact_secrets_in_text(
            "error for https://api.example/3?api_key=SECRET_TMDB_KEY&language=zh-CN",
        );
        assert!(!redacted.contains("SECRET_TMDB_KEY"));
        assert!(redacted.contains("api_key=[REDACTED]"));
        assert!(redacted.contains("language=zh-CN"));
    }

    #[test]
    fn redacts_bearer_and_json_forms() {
        let redacted =
            redact_secrets_in_text("{\"token\": \"abc\"} Authorization: Bearer SECRET_BEARER");
        assert!(!redacted.contains("abc"));
        assert!(!redacted.contains("SECRET_BEARER"));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn redacts_exact_configured_secrets_including_url_encoded_forms() {
        let secret = "SECRET/KEY+VAL";
        let encoded: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
        let lower_encoded = encoded.to_ascii_lowercase();
        let redacted = redact_exact_secrets(
            &format!("raw {secret} encoded {encoded} lower {lower_encoded}"),
            &[secret],
        );
        assert!(!redacted.contains(secret));
        assert!(!redacted.contains(&encoded));
        assert!(!redacted.contains(&lower_encoded));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn redacts_extended_secret_parameters_case_insensitively_and_encoded() {
        let text = r#"PASSKEY=SECRET_PASSKEY password=SECRET_PASSWORD Secret=SECRET_VALUE AUTHKEY=SECRET_AUTHKEY passkey%3DSECRET_PASSKEY_ENCODED password%3dSECRET_PASSWORD_ENCODED secret%3DSECRET_VALUE_ENCODED authkey%3dSECRET_AUTHKEY_ENCODED passkey%3DSECRET_PASSKEY_ENCODED {"passkey": "SECRET_JSON_PASSKEY", "password": "SECRET_JSON_PASSWORD", "secret": "SECRET_JSON_SECRET", "authkey": "SECRET_JSON_AUTHKEY"}"#;
        let redacted = redact_secrets_in_text(text);
        for secret in [
            "SECRET_PASSKEY",
            "SECRET_PASSWORD",
            "SECRET_VALUE",
            "SECRET_AUTHKEY",
            "SECRET_PASSKEY_ENCODED",
            "SECRET_PASSWORD_ENCODED",
            "SECRET_VALUE_ENCODED",
            "SECRET_AUTHKEY_ENCODED",
            "SECRET_JSON_PASSKEY",
            "SECRET_JSON_PASSWORD",
            "SECRET_JSON_SECRET",
            "SECRET_JSON_AUTHKEY",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert!(redacted.contains("PASSKEY=[REDACTED]"), "{redacted}");
        assert!(redacted.contains("password=[REDACTED]"), "{redacted}");
        assert!(redacted.contains("Secret=[REDACTED]"), "{redacted}");
        assert!(redacted.contains("AUTHKEY=[REDACTED]"), "{redacted}");
        assert!(redacted.contains("password%3d[REDACTED]"), "{redacted}");
        assert!(redacted.contains("secret%3D[REDACTED]"), "{redacted}");
        assert!(redacted.contains("authkey%3d[REDACTED]"), "{redacted}");
        assert!(redacted.contains("passkey%3D[REDACTED]"), "{redacted}");
        assert!(redacted.contains("\"passkey\":[REDACTED]"), "{redacted}");
    }

    #[test]
    fn sanitizes_log_injection_characters() {
        let sanitized = sanitize_for_log("v1:tmdb:q=line1\nERROR fake log\r\tmore\u{0007}");
        assert!(!sanitized.contains('\n'));
        assert!(!sanitized.contains('\r'));
        assert!(!sanitized.contains('\t'));
        assert!(!sanitized.contains('\u{0007}'));
        assert!(sanitized.contains("\\n"));
        assert!(sanitized.contains("\\r"));
    }
    #[test]
    fn redacts_four_mib_token_repeats_linearly() {
        let body = "token=a ".repeat((4 * 1024 * 1024) / 8);
        let started = std::time::Instant::now();
        let redacted = redact_secrets_in_text(&body);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "4 MiB secret redaction took too long: {elapsed:?}"
        );
        assert!(
            !redacted.contains("token=a"),
            "token parameter value leaked"
        );
        assert_eq!(
            redacted.matches("[REDACTED]").count(),
            body.matches("token=").count()
        );
    }

    #[test]
    fn exact_redaction_ignores_secrets_shorter_than_four_bytes() {
        assert_eq!(redact_exact_secrets("111111", &["1"]), "111111");
        assert_eq!(redact_exact_secrets("aaaa", &["ab"]), "aaaa");
        assert_eq!(
            redact_exact_secrets("key=abcd", &["abcd"]),
            "key=[REDACTED]"
        );
        assert_eq!(
            redact_exact_secrets("key=12345", &["12345"]),
            "key=[REDACTED]"
        );
    }
}
