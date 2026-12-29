//! 脱敏与日志安全辅助函数。

const SECRET_QUERY_KEYS: [&str; 11] = [
    "api_key=",
    "apikey=",
    "access_token=",
    "token=",
    "authorization=",
    "authorization:",
    "\"api_key\":",
    "\"apikey\":",
    "\"access_token\":",
    "\"token\":",
    "\"authorization\":",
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

/// 从任意文本（错误信息、响应体摘要）中抹掉常见凭据参数的值。
///
/// 例：`...?api_key=SECRET&language=zh-CN` → `...?api_key=[REDACTED]&language=zh-CN`。
pub(crate) fn redact_secrets_in_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0_usize;

    loop {
        let mut next: Option<(usize, usize)> = None;
        for needle in SECRET_QUERY_KEYS {
            if let Some(relative) = find_bytes(&lower_bytes[cursor..], needle.as_bytes()) {
                let position = cursor + relative;
                if next.is_none_or(|(best, _)| position < best) {
                    next = Some((position, needle.len()));
                }
            }
        }
        let Some((position, needle_len)) = next else {
            output.push_str(&text[cursor..]);
            break;
        };

        let mut value_start = position + needle_len;
        output.push_str(&text[cursor..value_start]);
        while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        // `authorization: Bearer <token>`：连同 Bearer 前缀一起跳过。
        if lower_bytes[value_start..].starts_with(b"bearer ") {
            value_start += b"bearer ".len();
            while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
                value_start += 1;
            }
        }
        let mut value_end = value_start;
        if value_start < bytes.len() && matches!(bytes[value_start], b'"' | b'\'') {
            // JSON/引号包裹的值：一直吞到配对的结束引号（支持反斜杠转义）。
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
    }
    output
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
    use super::{redact_secrets_in_text, sanitize_for_log};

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
    fn sanitizes_log_injection_characters() {
        let sanitized = sanitize_for_log("v1:tmdb:q=line1\nERROR fake log\r\tmore\u{0007}");
        assert!(!sanitized.contains('\n'));
        assert!(!sanitized.contains('\r'));
        assert!(!sanitized.contains('\t'));
        assert!(!sanitized.contains('\u{0007}'));
        assert!(sanitized.contains("\\n"));
        assert!(sanitized.contains("\\r"));
    }
}
