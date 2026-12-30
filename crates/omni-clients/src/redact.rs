//! 脱敏与日志安全辅助函数。

use std::collections::HashMap;

const SECRET_KEY_NAMES: [&str; 16] = [
    "api_key",
    "apikey",
    "x_api_key",
    "x-api-key",
    "api-key",
    "access_token",
    "token",
    "authorization",
    "passkey",
    "password",
    "secret",
    "authkey",
    "key",
    "sig",
    "signature",
    "cookie",
];

/// 把敏感 `Option<String>` 渲染为 `Some("[REDACTED]")` / `None`，供 Debug 实现使用。
pub(crate) fn redacted_secret(value: &Option<String>) -> Option<&'static str> {
    value.as_ref().map(|_| omni_core::REDACTED)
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
            output = output.replace(&secret, omni_core::REDACTED);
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

/// 扫描非 `[` 开头（或后方完全不存在 `]`）的值，返回替换结束位置。
///
/// 内部 `[`/`]` 配对消费；顶层连续 `]` 仅在其后是末尾、分隔符或控制字符时
/// 视为外层定界符停止，否则整批 `]` 作为值内部字符继续消费。
fn scan_plain_value_end(bytes: &[u8], start: usize) -> usize {
    let mut value_end = start;
    let mut open_brackets = 0_usize;
    while value_end < bytes.len() {
        let byte = bytes[value_end];
        if byte == b'[' {
            open_brackets = open_brackets.saturating_add(1);
            value_end += 1;
            continue;
        }
        if byte == b']' {
            if open_brackets > 0 {
                open_brackets -= 1;
                value_end += 1;
                continue;
            }
            let mut lookahead = value_end + 1;
            while bytes.get(lookahead) == Some(&b']') {
                lookahead += 1;
            }
            let outer_delimiter = match bytes.get(lookahead) {
                None => true,
                Some(&next) => is_secret_delimiter(next) || next.is_ascii_control(),
            };
            if outer_delimiter {
                break;
            }
            value_end = lookahead;
            continue;
        }
        if is_secret_delimiter(byte) {
            break;
        }
        value_end += 1;
    }
    value_end
}

/// 单趟栈式扫描 `[`/`]`，返回 `open_bracket_pos -> close_bracket_pos`。
///
/// 仅当栈非空且引号前一字节是 `[`、`,`、`:`、`{` 或空白时进入引号模式，避免
/// `api_key=[a'b]` 这类非 JSON 字符串里的孤立撇号吞掉闭合方括号；`{` 覆盖
/// JSON 对象首键紧跟在 `{` 后的合法形态。`reset_quote_on_newline` 用于跨行
/// 延展扫描：换行会重置未闭合引号状态，但括号栈跨行保留以支持 pretty JSON。
fn scan_bracket_matches(
    bytes: &[u8],
    start: usize,
    end: usize,
    reset_quote_on_newline: bool,
) -> HashMap<usize, usize> {
    let mut matches = HashMap::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut quote: Option<u8> = None;
    let mut index = start;
    while index < end {
        let byte = bytes[index];
        if reset_quote_on_newline && matches!(byte, b'\r' | b'\n') {
            quote = None;
            index += 1;
            continue;
        }
        if let Some(expected) = quote {
            if byte == b'\\' {
                let next = index + 1;
                if next < end && !matches!(bytes[next], b'\r' | b'\n') {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            if byte == expected {
                quote = None;
            }
            index += 1;
            continue;
        }
        if !stack.is_empty()
            && matches!(byte, b'"' | b'\'')
            && index > start
            && matches!(
                bytes[index - 1],
                b'[' | b',' | b':' | b'{' | b' ' | b'\t' | b'\r' | b'\n'
            )
        {
            quote = Some(byte);
            index += 1;
            continue;
        }
        match byte {
            b'[' => stack.push(index),
            b']' => {
                if let Some(open) = stack.pop() {
                    matches.insert(open, index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    matches
}

fn build_bracket_matches(
    bytes: &[u8],
    line_start: usize,
    line_end: usize,
) -> HashMap<usize, usize> {
    scan_bracket_matches(bytes, line_start, line_end, false)
}

fn build_continuation_matches(bytes: &[u8], start: usize) -> HashMap<usize, usize> {
    scan_bracket_matches(bytes, start, bytes.len(), true)
}

fn line_bounds(bytes: &[u8], position: usize) -> (usize, usize) {
    let start = bytes[..position]
        .iter()
        .rposition(|byte| matches!(byte, b'\r' | b'\n'))
        .map_or(0, |position| position + 1);
    let end = bytes[position..]
        .iter()
        .position(|byte| matches!(byte, b'\r' | b'\n'))
        .map_or(bytes.len(), |offset| position + offset);
    (start, end)
}

/// 扫描未配对 `[` 开头值的结束位置：到行尾或引号外首个定界符为止。
///
/// 引号进入条件与旧版括号扫描一致（任意引号进入引号模式，支持反斜杠转义），
/// 避免 `api_key=["TOPSECRET` 这类未闭合引号在首个 `"` 处提前截断泄漏。
fn scan_unclosed_bracket_value_end(bytes: &[u8], start: usize, line_end: usize) -> usize {
    let mut index = start;
    let mut quote: Option<u8> = None;
    let mut open_brackets = 0_usize;
    while index < line_end {
        let byte = bytes[index];
        if let Some(expected) = quote {
            if byte == b'\\' {
                let next = index + 1;
                if next < line_end && !matches!(bytes[next], b'\r' | b'\n') {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            if byte == expected {
                quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
            index += 1;
            continue;
        }
        if byte == b'[' {
            open_brackets = open_brackets.saturating_add(1);
            index += 1;
            continue;
        }
        if byte == b']' {
            if open_brackets > 0 {
                open_brackets -= 1;
                index += 1;
                continue;
            }
            let mut lookahead = index + 1;
            while bytes.get(lookahead) == Some(&b']') {
                lookahead += 1;
            }
            let outer_delimiter = match bytes.get(lookahead) {
                None => true,
                Some(&next) => is_secret_delimiter(next) || next.is_ascii_control(),
            };
            if outer_delimiter {
                break;
            }
            index = lookahead;
            continue;
        }
        if is_secret_delimiter(byte) {
            break;
        }
        index += 1;
    }
    index
}

/// 从任意文本（错误信息、响应体摘要）中抹掉常见凭据参数的值。
///
/// 例：`...?api_key=SECRET&language=zh-CN` → `...?api_key=[REDACTED]&language=zh-CN`。
pub fn redact_secrets_in_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0_usize;
    let mut search = 0_usize;
    // 按行懒加载的单趟括号配对表：`(line_start, line_end, open -> close)`。
    // 只有真正遇到 `[` 开头的未脱敏敏感值时才扫描当前行一次，整段输入总计 O(n)。
    let mut bracket_cache: Option<(usize, usize, HashMap<usize, usize>)> = None;
    // 当前行未配对时，按需从该值起点向后续行延展一次配对表；之后所有 `[` 值
    // 直接查表，整段输入仍只做常数次线性扫描，并覆盖 pretty-printed JSON 数组。
    let mut continuation_matches: Option<HashMap<usize, usize>> = None;
    // 未配对值的行尾缓存，避免同一行多个未配对值反复扫描行尾。
    let mut unclosed_line_bounds: Option<(usize, usize)> = None;

    loop {
        let Some((position, matched)) = find_next_secret_key(bytes, search) else {
            output.push_str(&text[cursor..]);
            break;
        };

        let mut value_start = position + matched.len;
        output.push_str(&text[cursor..value_start]);
        while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        let mut value_end;
        let mut quoted_value = None;
        if value_start < bytes.len() && matches!(bytes[value_start], b'"' | b'\'') {
            // JSON / 引号包裹的值：一直吞到配对的结束引号（支持反斜杠转义）。
            let quote = bytes[value_start];
            quoted_value = Some(quote);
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
        } else if matched.authorization {
            // Authorization 的凭据可能是任意 scheme（Basic/Digest/...），不能只跳过
            // Bearer；整段凭据值脱敏到行尾/分号；若值中出现引号则连同配对引号内容
            // 一起脱敏，避免引号内的凭据泄漏。
            value_end = authorization_value_end(bytes, value_start);
        } else if value_start < bytes.len() && bytes[value_start] == b'[' {
            // 方括号包裹的值（如 `api_key=[secret]`、JSON 数组、带空格/引号/控制字符
            // 的值）：按行单趟配对表 O(1) 查闭合 `]` 并整体消费，避免替换后遗留原始
            // `]` 导致下游 URL 扫描提前终止并泄漏后续参数。
            let redacted = omni_core::REDACTED.as_bytes();
            if bytes[value_start..].starts_with(redacted) {
                let after_redacted = value_start + redacted.len();
                let mut probe = after_redacted;
                while bytes.get(probe) == Some(&b']') {
                    probe += 1;
                }
                if probe < bytes.len()
                    && !is_secret_delimiter(bytes[probe])
                    && !bytes[probe].is_ascii_control()
                {
                    // 已脱敏前缀后仍有活尾巴（如 `]SECRET`）：从尾巴继续扫描并整体
                    // 替换为单个哨兵，防止尾部凭据泄漏。
                    value_end = scan_plain_value_end(bytes, probe);
                } else if probe > after_redacted && matches!(bytes.get(probe), Some(b'&' | b'#')) {
                    // 旧形态多出的 `]` 紧接 `&`/`#`：属于被脱敏尾巴，一并消费。
                    value_end = probe;
                } else {
                    // 末尾/空白/控制字符/其他定界符前的外层 `]` 必须保留，
                    // 保证二次调用严格幂等。
                    value_end = after_redacted;
                }
            } else {
                let close_pos = if let Some(matches) = continuation_matches.as_ref() {
                    matches.get(&value_start).copied()
                } else {
                    let needs_line = bracket_cache
                        .as_ref()
                        .is_none_or(|(start, end, _)| value_start < *start || value_start >= *end);
                    if needs_line {
                        let (line_start, line_end) = line_bounds(bytes, value_start);
                        bracket_cache = Some((
                            line_start,
                            line_end,
                            build_bracket_matches(bytes, line_start, line_end),
                        ));
                    }
                    let line_close = bracket_cache
                        .as_ref()
                        .and_then(|(_, _, matches)| matches.get(&value_start).copied());
                    if line_close.is_some() {
                        line_close
                    } else {
                        let matches = build_continuation_matches(bytes, value_start);
                        let close = matches.get(&value_start).copied();
                        continuation_matches = Some(matches);
                        close
                    }
                };
                if let Some(close_pos) = close_pos {
                    let end = close_pos + 1;
                    let mut probe = end;
                    while bytes.get(probe) == Some(&b']') {
                        probe += 1;
                    }
                    if probe < bytes.len()
                        && !is_secret_delimiter(bytes[probe])
                        && !bytes[probe].is_ascii_control()
                    {
                        // 闭合 `]`（及其后的连续 `]`）后紧跟非定界符活尾巴：
                        // 从尾巴继续扫描，整体替换为单个哨兵。
                        value_end = scan_plain_value_end(bytes, probe);
                    } else {
                        // 保留外层闭合标点（如 JSON 对象的 `}` 或句子中的空格）。
                        value_end = end;
                    }
                } else {
                    // 本行及后续行都没有配对 `]`：引号感知地一次消费到行尾/定界符，
                    // 避免未闭合引号在首个 `"` 处截断而泄漏尾部内容。
                    let line_end = match unclosed_line_bounds {
                        Some((start, end)) if value_start >= start && value_start < end => end,
                        _ => {
                            let (start, end) = line_bounds(bytes, value_start);
                            unclosed_line_bounds = Some((start, end));
                            end
                        }
                    };
                    value_end = scan_unclosed_bracket_value_end(bytes, value_start, line_end);
                }
            }
        } else {
            // 非 `[` 开头的值也可能内嵌方括号（如 `api_key=abc]SECRET` 或
            // `api_key=prefix[secret]`）：内部 `]` 消费继续；连续 `]` 只有在后面
            // 是末尾/分隔符/控制字符时才作为外层定界符停止并保留。
            value_end = scan_plain_value_end(bytes, value_start);
        }
        if let Some(quote) = quoted_value {
            output.push(char::from(quote));
            output.push_str(omni_core::REDACTED);
            output.push(char::from(quote));
        } else {
            output.push_str(omni_core::REDACTED);
        }
        cursor = value_end;
        if cursor >= bytes.len() {
            break;
        }
        search = cursor;
    }
    output
}

struct SecretMatch {
    len: usize,
    authorization: bool,
}

fn authorization_value_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    let mut quote = None;
    while end < bytes.len() {
        let byte = bytes[end];
        if let Some(expected) = quote {
            if byte == b'\\' {
                end = (end + 2).min(bytes.len());
                continue;
            }
            end += 1;
            if byte == expected {
                break;
            }
        } else if matches!(byte, b'\r' | b'\n' | b';') {
            break;
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
            end += 1;
        } else {
            end += 1;
        }
    }
    end
}

/// 在 `bytes[pos..]` 处匹配凭据键名与可选空白的 `:`/`=`（以及 URL 编码 `%3d`）。
fn match_secret_at(bytes: &[u8], pos: usize) -> Option<SecretMatch> {
    if bytes.get(pos) == Some(&b'"') {
        let key_start = pos + 1;
        // 所有 JSON 敏感键名都很短（最长 authorization/x-api-key 等远小于 32
        // 字节）。限制窗口可避免面对海量 `\"` 时反复向尾部扫描退化为 O(n²)。
        if bytes
            .get(key_start)
            .is_none_or(|byte| !byte.is_ascii_alphabetic())
        {
            return None;
        }
        const MAX_JSON_KEY_BYTES: usize = 32;
        let max_end = (key_start + MAX_JSON_KEY_BYTES).min(bytes.len());
        let mut key_end = key_start;
        while key_end < max_end && bytes[key_end] != b'"' {
            if matches!(bytes[key_end], b'\\' | b'\r' | b'\n') {
                return None;
            }
            key_end += 1;
        }
        if bytes.get(key_end) != Some(&b'"') {
            return None;
        }
        let key_bytes = &bytes[key_start..key_end];
        let key = SECRET_KEY_NAMES
            .iter()
            .find(|name| key_bytes.eq_ignore_ascii_case(name.as_bytes()))?;
        let (end, encoded) = match_separator(bytes, key_end + 1)?;
        return Some(SecretMatch {
            len: end - pos,
            authorization: *key == "authorization" && !encoded,
        });
    }
    let indices: &[usize] = match bytes[pos].to_ascii_lowercase() {
        b'a' => &[0, 1, 4, 5, 7, 11],
        b't' => &[6],
        b'p' => &[8, 9],
        b's' => &[10, 13, 14],
        b'k' => &[12],
        b'c' => &[15],
        b'x' => &[2, 3],
        _ => return None,
    };
    for &index in indices {
        let key = SECRET_KEY_NAMES[index];
        let key_bytes = key.as_bytes();
        if bytes.len() - pos < key_bytes.len() {
            continue;
        }
        if !bytes[pos..pos + key_bytes.len()].eq_ignore_ascii_case(key_bytes) {
            continue;
        }
        let Some((end, encoded)) = match_separator(bytes, pos + key_bytes.len()) else {
            continue;
        };
        return Some(SecretMatch {
            len: end - pos,
            authorization: key == "authorization" && !encoded,
        });
    }
    None
}

fn match_separator(bytes: &[u8], mut index: usize) -> Option<(usize, bool)> {
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    if index < bytes.len() && matches!(bytes[index], b':' | b'=') {
        return Some((index + 1, false));
    }
    if bytes.len() - index >= 3 && bytes[index..index + 3].eq_ignore_ascii_case(b"%3d") {
        return Some((index + 3, true));
    }
    None
}

/// 在 `bytes[pos..]` 处匹配任一凭据参数名，返回位置与匹配信息。
fn find_next_secret_key(bytes: &[u8], from: usize) -> Option<(usize, SecretMatch)> {
    let mut position = from;
    while position < bytes.len() {
        let byte = bytes[position];
        let maybe_secret = matches!(
            byte,
            b'a' | b'A'
                | b't'
                | b'T'
                | b'p'
                | b'P'
                | b's'
                | b'S'
                | b'k'
                | b'K'
                | b'c'
                | b'C'
                | b'x'
                | b'X'
                | b'"'
        );
        if maybe_secret {
            let next = bytes.get(position + 1).copied().unwrap_or(0);
            let second_ok = if byte == b'"' {
                next.is_ascii_alphabetic()
            } else {
                let second = next.to_ascii_lowercase();
                match byte.to_ascii_lowercase() {
                    b'a' => matches!(second, b'p' | b'c' | b'u'),
                    b't' => second == b'o',
                    b'p' => second == b'a',
                    b's' => matches!(second, b'e' | b'i'),
                    b'k' => second == b'e',
                    b'c' => second == b'o',
                    b'x' => matches!(second, b'_' | b'-'),
                    _ => false,
                }
            };
            if second_ok {
                if let Some(matched) = match_secret_at(bytes, position) {
                    return Some((position, matched));
                }
            }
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
    fn redacts_generic_key_sig_and_cookie_forms_including_encoding() {
        let text = "key=SECRET_KEY_VALUE&sig=SECRET_SIG_VALUE&key%3dSECRET_ENCODED                     {\"key\":\"SECRET_JSON_KEY\",\"cookie\":\"SECRET_COOKIE\"}                     Cookie: SECRET_COOKIE_HEADER";
        let redacted = redact_secrets_in_text(text);
        for secret in [
            "SECRET_KEY_VALUE",
            "SECRET_SIG_VALUE",
            "SECRET_ENCODED",
            "SECRET_JSON_KEY",
            "SECRET_COOKIE",
            "SECRET_COOKIE_HEADER",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert!(redacted.contains("key=[REDACTED]"), "{redacted}");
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
        assert!(
            redacted.contains("\"passkey\":\"[REDACTED]\""),
            "{redacted}"
        );
    }

    #[test]
    fn redacts_bracketed_secret_values_without_leaking_following_parameters() {
        let redacted = redact_secrets_in_text("https://x/?api_key=[secret]&foo=SECRET");
        assert_eq!(
            redacted,
            format!("https://x/?api_key={}&foo=SECRET", omni_core::REDACTED)
        );
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("[REDACTED]]"));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);
        let single = format!("https://x/?api_key={}&foo=SECRET", omni_core::REDACTED);
        assert_eq!(redact_secrets_in_text(&single), single);
        let legacy_double = format!("https://x/?api_key={}]&foo=SECRET", omni_core::REDACTED);
        assert_eq!(
            redact_secrets_in_text(&legacy_double),
            format!("https://x/?api_key={}&foo=SECRET", omni_core::REDACTED)
        );
    }

    #[test]
    fn redacts_bracketed_json_spaces_quotes_and_control_characters() {
        let cases = [
            (
                "{\"api_key\":[\"secret\"]}".to_owned(),
                format!("{{\"api_key\":{}}}", omni_core::REDACTED),
            ),
            (
                "{\"api_key\":[\"a]b\", {\"nested\": [1, 2]}]}".to_owned(),
                format!("{{\"api_key\":{}}}", omni_core::REDACTED),
            ),
            (
                "api_key=[prefix SECRET]&foo=BAR".to_owned(),
                format!("api_key={}&foo=BAR", omni_core::REDACTED),
            ),
            (
                "api_key=[abc\u{0001}SUPERSECRET]".to_owned(),
                format!("api_key={}", omni_core::REDACTED),
            ),
            (
                "api_key=[abc&foo=BAR".to_owned(),
                format!("api_key={}&foo=BAR", omni_core::REDACTED),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("secret"), "input {input:?}");
            assert!(!redacted.contains("SUPERSECRET"), "input {input:?}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "idempotent {input:?}"
            );
        }
    }

    #[test]
    fn redacts_non_bracket_values_containing_brackets_and_redacted_tails() {
        let cases = [
            (
                "api_key=abc]SECRET&foo=BAR".to_owned(),
                format!("api_key={}&foo=BAR", omni_core::REDACTED),
            ),
            (
                "api_key=prefix[secret]&foo=BAR".to_owned(),
                format!("api_key={}&foo=BAR", omni_core::REDACTED),
            ),
            (
                "[api_key=abc] trailing".to_owned(),
                format!("[api_key={}] trailing", omni_core::REDACTED),
            ),
            (
                format!("api_key={}SECRET", omni_core::REDACTED),
                format!("api_key={}", omni_core::REDACTED),
            ),
            (
                format!("api_key={}]&foo=BAR", omni_core::REDACTED),
                format!("api_key={}&foo=BAR", omni_core::REDACTED),
            ),
            (
                format!("api_key={}]SECRET", omni_core::REDACTED),
                format!("api_key={}", omni_core::REDACTED),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "input {input:?}");
            assert!(!redacted.contains("secret"), "input {input:?}");
        }
        let idempotent = format!("api_key={}&foo=BAR", omni_core::REDACTED);
        assert_eq!(redact_secrets_in_text(&idempotent), idempotent);
    }

    #[test]
    fn redacts_long_json_arrays_without_byte_limit_truncation() {
        let long_value = "a".repeat(5000);
        let input = format!("{{\"api_key\":[\"secret\",\"TOPSECRET\",\"{long_value}\"]}}");
        let redacted = redact_secrets_in_text(&input);
        assert_eq!(redacted, format!("{{\"api_key\":{}}}", omni_core::REDACTED));
        assert!(!redacted.contains("TOPSECRET"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains(&long_value));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);
    }

    #[test]
    fn redacts_unclosed_long_bracket_value_in_linear_time() {
        let mut input = "api_key=[".to_owned();
        input.push_str(&"a".repeat(100_000));
        let started = std::time::Instant::now();
        let redacted = redact_secrets_in_text(&input);
        let elapsed = started.elapsed();
        assert_eq!(redacted, format!("api_key={}", omni_core::REDACTED));
        assert!(!redacted.contains("aaaa"));
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "100 KB unclosed bracket redaction took too long: {elapsed:?}"
        );
    }

    #[test]
    fn redacts_single_quoted_bracket_values_with_inner_brackets() {
        let input = "api_key=['a]b','TOPSECRET']";
        let redacted = redact_secrets_in_text(input);
        assert_eq!(redacted, format!("api_key={}", omni_core::REDACTED));
        assert!(!redacted.contains("TOPSECRET"));
        assert!(!redacted.contains("a]b"));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);
    }

    #[test]
    fn redacts_consecutive_inner_closing_brackets_in_plain_values() {
        let redacted = redact_secrets_in_text("api_key=abc]]SECRET&foo=BAR");
        assert_eq!(redacted, format!("api_key={}&foo=BAR", omni_core::REDACTED));
        assert!(!redacted.contains("SECRET"));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);
    }

    #[test]
    fn redacted_outer_bracket_is_preserved_and_idempotent() {
        let input = "[api_key=abc] trailing";
        let expected = format!("[api_key={}] trailing", omni_core::REDACTED);
        let first = redact_secrets_in_text(input);
        assert_eq!(first, expected);
        assert_eq!(redact_secrets_in_text(&first), expected);

        let legacy_query = format!("api_key={}]&foo=BAR", omni_core::REDACTED);
        assert_eq!(
            redact_secrets_in_text(&legacy_query),
            format!("api_key={}&foo=BAR", omni_core::REDACTED)
        );
        let legacy_tail = format!("api_key={}]SECRET", omni_core::REDACTED);
        assert_eq!(
            redact_secrets_in_text(&legacy_tail),
            format!("api_key={}", omni_core::REDACTED)
        );
        let direct_tail = format!("api_key={}SECRET", omni_core::REDACTED);
        assert_eq!(
            redact_secrets_in_text(&direct_tail),
            format!("api_key={}", omni_core::REDACTED)
        );
        let direct_query = format!("api_key={}SECRET&foo=BAR", omni_core::REDACTED);
        assert_eq!(
            redact_secrets_in_text(&direct_query),
            format!("api_key={}&foo=BAR", omni_core::REDACTED)
        );
    }

    #[test]
    fn redaction_scales_linearly_on_bracket_delimiter_amplification() {
        for blocks in [(1024 * 1024) / 10, 5_000] {
            let mut payload = "api_key=[&".repeat(blocks);
            payload.push(']');
            let started = std::time::Instant::now();
            let redacted = redact_secrets_in_text(&payload);
            let elapsed = started.elapsed();
            let budget_ms = if cfg!(debug_assertions) { 100 } else { 20 };
            assert!(
                elapsed < std::time::Duration::from_millis(budget_ms),
                "bracket delimiter amplification redaction took {elapsed:?} (budget {budget_ms} ms)"
            );
            assert_eq!(
                redacted.matches("api_key=").count(),
                payload.matches("api_key=").count()
            );
            assert!(!redacted.contains("api_key=[&"));
        }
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

    #[test]
    fn redacts_authorization_arbitrary_schemes_and_spaced_key_separators() {
        let text = "Authorization: Basic SECRET_BASIC\nAuthorization: Digest username=alice,response=SECRET_DIGEST\nAuthorization: CustomScheme SECRET_CUSTOM\napi_key: SECRET_COLON\napi_key = SECRET_SPACED\nX-Api-Key : SECRET_HEADER\ntoken: SECRET_TOKEN\nsecret: SECRET_SECRET\npassword: SECRET_PASSWORD\nx_api_key=SECRET_XAPI\npassword = SECRET_PASSWORD_SPACED";
        let redacted = redact_secrets_in_text(text);
        for secret in [
            "SECRET_BASIC",
            "SECRET_DIGEST",
            "username=alice",
            "response=SECRET_DIGEST",
            "SECRET_CUSTOM",
            "SECRET_COLON",
            "SECRET_SPACED",
            "SECRET_HEADER",
            "SECRET_TOKEN",
            "SECRET_SECRET",
            "SECRET_PASSWORD",
            "SECRET_XAPI",
            "SECRET_PASSWORD_SPACED",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert!(redacted.contains("Authorization:[REDACTED]"), "{redacted}");
        assert!(redacted.contains("api_key:[REDACTED]"), "{redacted}");
        assert!(redacted.contains("api_key =[REDACTED]"), "{redacted}");
        assert!(redacted.contains("X-Api-Key :[REDACTED]"), "{redacted}");
        assert!(redacted.contains("password:[REDACTED]"), "{redacted}");
    }

    #[test]
    fn redaction_preserves_json_quotes_and_parseability() {
        let input = r#"{"title":"Movie","key":"business-value","token_count":42}"#;
        let redacted = redact_secrets_in_text(input);
        assert_eq!(
            redacted,
            r#"{"title":"Movie","key":"[REDACTED]","token_count":42}"#
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&redacted).expect("redacted JSON remains parseable");
        assert_eq!(parsed["title"], "Movie");
        assert_eq!(parsed["token_count"], 42);
    }

    #[test]
    fn redaction_scales_linearly_on_adversarial_one_mib_inputs() {
        let budget_ms = if cfg!(debug_assertions) { 50 } else { 10 };
        let mut bracket_payload = "api_key=[".repeat((1024 * 1024) / 9);
        bracket_payload.push_str(&"a".repeat(1024 * 1024 - bracket_payload.len()));
        let cases = [
            ("escaped_quotes", "\\\"".repeat(512 * 1024)),
            ("quotes", "\"".repeat(1024 * 1024)),
            ("https", "https://".repeat(128 * 1024)),
            ("api_key", "api_key:".repeat(128 * 1024)),
            ("brackets", bracket_payload),
        ];
        for (name, payload) in cases {
            assert_eq!(payload.len(), 1024 * 1024, "{name} payload size");
            let started = std::time::Instant::now();
            let redacted = redact_secrets_in_text(&payload);
            let elapsed = started.elapsed();
            assert!(
                elapsed < std::time::Duration::from_millis(budget_ms),
                "{name} 1 MiB redaction took {elapsed:?} (budget {budget_ms} ms)"
            );
            assert!(!redacted.is_empty());
        }
    }

    #[test]
    fn redacts_very_long_json_arrays_without_budget_truncation() {
        let long_value = "a".repeat(70_000);
        let input = format!("{{\"api_key\":[\"secret\",\"TOPSECRET\",\"{long_value}\"]}}");
        let redacted = redact_secrets_in_text(&input);
        assert_eq!(redacted, format!("{{\"api_key\":{}}}", omni_core::REDACTED));
        assert!(!redacted.contains("TOPSECRET"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains(&long_value));
        assert!(!redacted.contains("aaaa"));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);
    }

    #[test]
    fn redacts_pretty_printed_json_and_unclosed_quoted_bracket_values() {
        let cases = [
            (
                "{\"api_key\":[\"TOPSECRET\",{\"a,\": []}]}".to_owned(),
                format!("{{\"api_key\":{}}}", omni_core::REDACTED),
            ),
            (
                "{\"api_key\":[{\"a]b\":\"c\"},\"TOPSECRET\"]}".to_owned(),
                format!("{{\"api_key\":{}}}", omni_core::REDACTED),
            ),
            (
                "{\"api_key\":[\n\"secret\",\"TOPSECRET\"\n]}".to_owned(),
                format!("{{\"api_key\":{}}}", omni_core::REDACTED),
            ),
            (
                "api_key=[\"TOPSECRET".to_owned(),
                format!("api_key={}", omni_core::REDACTED),
            ),
            (
                "api_key=[a\"b{\"c]TOPSECRET".to_owned(),
                format!("api_key={}", omni_core::REDACTED),
            ),
            (
                "api_key=[a'b{'c]TOPSECRET".to_owned(),
                format!("api_key={}", omni_core::REDACTED),
            ),
            (
                "api_key=[a[b]TOPSECRET".to_owned(),
                format!("api_key={}", omni_core::REDACTED),
            ),
            (
                "api_key=[[a]TOPSECRET".to_owned(),
                format!("api_key={}", omni_core::REDACTED),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(
                !redacted.contains("TOPSECRET"),
                "leaked TOPSECRET: {input:?}"
            );
            assert!(!redacted.contains("secret"), "leaked secret: {input:?}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn redacts_arrays_after_bracket_delimiter_prefix_in_linear_time() {
        let long_value = "a".repeat(5_000);
        let mut input = "api_key=[&".repeat(7_000);
        input.push(']');
        input.push_str(&format!(
            "{{\"api_key\":[\"secret\",\"TOPSECRET\",\"{long_value}\"]}}"
        ));
        let started = std::time::Instant::now();
        let redacted = redact_secrets_in_text(&input);
        let elapsed = started.elapsed();
        let budget_ms = if cfg!(debug_assertions) { 100 } else { 20 };
        assert!(
            elapsed < std::time::Duration::from_millis(budget_ms),
            "bracket prefix + array redaction took {elapsed:?} (budget {budget_ms} ms)"
        );
        assert!(!redacted.contains("TOPSECRET"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains(&long_value));
        assert!(!redacted.contains("aaaa"));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);
    }

    #[test]
    fn redacts_live_tails_after_closed_brackets_and_preserves_outer_delimiters() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "api_key=[a]SECRET&foo=BAR".to_owned(),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                "api_key=[a]]SECRET&foo=BAR".to_owned(),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                format!("api_key={redacted_value}SECRET&foo=BAR"),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                format!("api_key={redacted_value}]SECRET&foo=BAR"),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                format!("api_key={redacted_value}]&foo=BAR"),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                format!("api_key={redacted_value}]]&foo=BAR"),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                format!("api_key={redacted_value}]#frag"),
                format!("api_key={redacted_value}#frag"),
            ),
            (
                "api_key=[a'b]&foo=BAR".to_owned(),
                format!("api_key={redacted_value}&foo=BAR"),
            ),
            (
                "[api_key=abc] trailing".to_owned(),
                format!("[api_key={redacted_value}] trailing"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {input:?}");
            assert!(!redacted.contains("secret"), "leaked secret: {input:?}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }
}
