//! 敏感键名归一化与判定（全仓唯一权威实现）。

/// 全仓统一脱敏占位符（含闭合方括号）：`[REDACTED]`。
///
/// 所有日志、Debug、错误响应与工具输出脱敏都必须引用此常量，避免历史上
/// 缺失闭合方括号的旧脱敏标记漂移导致下游 URL 扫描提前终止。
pub const REDACTED: &str = "[REDACTED]";

/// 按词段匹配的敏感段（snake_case 形式）。
///
/// 包含全部凭据词段以及仅用于结构化键（JSON 对象键、工具输出、插件配置）
/// 的 `headers` / `header` / `body` / `bodies` 段；自由文本判定通过
/// [`is_sensitive_text_key`] 排除后者，避免把 `body=hello`、`headers: 2`、
/// `header: 2`、`bodies=2` 这类普通日志误脱敏。
const SENSITIVE_SEGMENTS: [&[u8]; 24] = [
    b"secret",
    b"token",
    b"password",
    b"passwd",
    b"cookie",
    b"passkey",
    b"apikey",
    b"authorization",
    b"credential",
    b"authkey",
    b"key",
    b"pin",
    b"otp",
    b"jwt",
    b"pwd",
    b"pass",
    b"auth",
    b"sig",
    b"signature",
    b"privatekey",
    b"headers",
    b"header",
    b"body",
    b"bodies",
];

/// 仅对结构化键敏感的段：JSON 对象键、Agent 工具输出与插件配置整体脱敏，
/// 自由文本 `key=value` / `header: value` 中保持原样。
const STRUCTURED_ONLY_SEGMENTS: [&[u8]; 4] = [b"headers", b"header", b"body", b"bodies"];

/// 无歧义长凭据词根：除词段匹配外也支持作为复合键名子串命中
/// （如 `mytoken`、`clientsecret`、`dbpassword`、`csrftoken`、`cookiecloud`）。
///
/// 短词（`key`、`pin`、`otp`、`jwt`、`pwd`、`pass`、`auth`、`sig`、
/// `signature`、`headers`、`body`）不在此列，仍严格仅按词段匹配，避免
/// `monkey`、`keyboard`、`author`、`bypass`、`design`、`assign`、
/// `opinion`、`somebody` 等普通词被误脱敏。
const SUBSTRING_SENSITIVE_ROOTS: [&[u8]; 10] = [
    b"secret",
    b"token",
    b"password",
    b"passwd",
    b"cookie",
    b"apikey",
    b"passkey",
    b"authkey",
    b"credential",
    b"authorization",
];

/// 虽包含长凭据词根但属于普通英文词/工具名的词段，不参与子串命中
/// （如 `secretary`、`tokenizer`、`secretive`、`cookiecutter`）。
const PLAIN_WORD_SEGMENTS: [&[u8]; 18] = [
    b"secretary",
    b"secretaries",
    b"secretarial",
    b"secretariat",
    b"secretive",
    b"secretly",
    b"secretion",
    b"secretions",
    b"tokenizer",
    b"tokenizers",
    b"tokenize",
    b"tokenized",
    b"tokenizes",
    b"tokenizing",
    b"tokenization",
    b"tokenizations",
    b"cookiecutter",
    b"cookiecutters",
];

/// 精确匹配的敏感键名（归一化后）。
const EXACT_SENSITIVE_KEYS: [&[u8]; 19] = [
    b"key",
    b"headers",
    b"header",
    b"body",
    b"bodies",
    b"passkey",
    b"device_key",
    b"access_key",
    b"signing_key",
    b"api_key",
    b"x_api_key",
    b"private_key",
    b"access_token",
    b"secret",
    b"token",
    b"cookie",
    b"authorization",
    b"sig",
    b"signature",
];

const fn marker_mask(marker: &[u8]) -> u64 {
    let mut mask = 0_u64;
    let mut index = 0_usize;
    while index < marker.len() {
        let byte = marker[index];
        if byte >= b'a' && byte <= b'z' {
            mask |= 1_u64 << (byte - b'a');
        }
        index += 1;
    }
    mask
}

/// 所有敏感键名都至少包含以下子串之一的全部字母，用于快速排除普通标识符
/// （如 `https`、`monkey`），避免热路径进入完整词段判定。
///
/// 每一个 `SENSITIVE_SEGMENTS` / `EXACT_SENSITIVE_KEYS` 都至少命中一项，
/// 单元测试 `marker_masks_cover_every_sensitive_segment_and_exact_key`
/// 会遍历断言，防止新增敏感词时遗漏掩码导致假阴性。
const SENSITIVE_MARKER_MASKS: [u64; 19] = [
    marker_mask(b"key"),
    marker_mask(b"token"),
    marker_mask(b"secret"),
    marker_mask(b"passw"),
    marker_mask(b"cookie"),
    marker_mask(b"authorization"),
    marker_mask(b"credential"),
    marker_mask(b"private"),
    marker_mask(b"headers"),
    marker_mask(b"header"),
    marker_mask(b"body"),
    marker_mask(b"bodies"),
    marker_mask(b"sig"),
    marker_mask(b"pin"),
    marker_mask(b"otp"),
    marker_mask(b"jwt"),
    marker_mask(b"pwd"),
    marker_mask(b"pass"),
    marker_mask(b"auth"),
];

/// 不超过该字节数的键使用栈上缓冲归一化，避免热路径反复堆分配。
const STACK_KEY_BYTES: usize = 64;

/// 将 kebab-case / snake_case / camelCase / PascalCase 键名归一化为 snake_case。
///
/// 例：`accessToken` → `access_token`、`x-api-key` → `x_api_key`、
/// `APIKey` → `api_key`、`用户Token` → `用户_token`、`用户token` → `用户_token`。
#[must_use]
pub fn normalize_key(key: &str) -> String {
    let bytes = key.as_bytes();
    let mut output = vec![0_u8; bytes.len().saturating_mul(2).saturating_add(1)];
    let len = normalize_key_bytes(bytes, &mut output);
    output.truncate(len);
    match String::from_utf8(output) {
        Ok(normalized) => normalized,
        Err(_) => key.to_owned(),
    }
}

fn normalize_key_bytes(key: &[u8], output: &mut [u8]) -> usize {
    let mut len = 0_usize;
    let mut previous: Option<u8> = None;
    for (index, &byte) in key.iter().enumerate() {
        if byte == b'-' {
            output[len] = b'_';
            len += 1;
            previous = Some(byte);
            continue;
        }
        if byte.is_ascii_uppercase() {
            let next = key.get(index + 1).copied();
            let boundary = previous.is_some_and(|previous| {
                (!previous.is_ascii_uppercase() && !matches!(previous, b'_' | b'-'))
                    || (previous.is_ascii_uppercase()
                        && next.is_some_and(|next| next.is_ascii_lowercase()))
            });
            if boundary {
                output[len] = b'_';
                len += 1;
            }
            output[len] = byte.to_ascii_lowercase();
            len += 1;
            previous = Some(byte);
            continue;
        }
        // 非 ASCII 前缀后接 ASCII 字母（如 `用户token`、`étoken`）同样构成词段边界。
        if byte.is_ascii_alphabetic() && previous.is_some_and(|previous| previous >= 0x80) {
            output[len] = b'_';
            len += 1;
        }
        output[len] = byte;
        len += 1;
        previous = Some(byte);
    }
    len
}

fn simple_key_bytes(key: &[u8], output: &mut [u8]) -> usize {
    for (index, &byte) in key.iter().enumerate() {
        output[index] = if byte == b'-' {
            b'_'
        } else {
            byte.to_ascii_lowercase()
        };
    }
    key.len()
}

fn key_letter_mask(key: &[u8]) -> u64 {
    let mut mask = 0_u64;
    for &byte in key {
        if byte.is_ascii_alphabetic() {
            mask |= 1_u64 << (byte.to_ascii_lowercase() - b'a');
        }
    }
    mask
}

fn contains_sensitive_marker(mask: u64) -> bool {
    SENSITIVE_MARKER_MASKS
        .iter()
        .any(|required| mask & *required == *required)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn last_nonempty_segment_is_count(form: &[u8]) -> bool {
    form.rsplit(|&byte| byte == b'_')
        .find(|segment| !segment.is_empty())
        .is_some_and(|segment| segment == b"count")
}

/// 判断归一化形态是否为计数白名单：`*_count` / camelCase `tokenCount`，以及
/// 连续大写不拆词的 `TOKENCOUNT`（仅全大写、无下划线且去掉尾部 `count` 后
/// 以敏感词结尾时启用，避免把 `TOKENACCOUNT`/`TOKEN_DISCOUNT` 或
/// `secretaccount` 这类普通复合键误判为计数）。
fn form_is_count(form: &[u8], all_caps: bool) -> bool {
    if last_nonempty_segment_is_count(form) {
        return true;
    }
    all_caps
        && !form.contains(&b'_')
        && form.strip_suffix(b"count").is_some_and(|stem| {
            !stem.is_empty() && form_ends_with_sensitive_root(stem) && form_is_sensitive(stem, true)
        })
}

fn form_ends_with_sensitive_root(form: &[u8]) -> bool {
    let singular = if form.ends_with(b"s") {
        singular_segment(form)
    } else {
        None
    };
    SENSITIVE_SEGMENTS
        .iter()
        .chain(SUBSTRING_SENSITIVE_ROOTS.iter())
        .any(|root| form.ends_with(root) || singular.is_some_and(|stem| stem.ends_with(root)))
}

/// 对长度 >= 4、以单个 `s` 结尾（排除 `ss`）且不属于普通英文词的词段，返回
/// 去掉复数后缀的候选词段。
///
/// 仅用于把 `keys` / `tokens` / `api_keys` 等复数形态归一为已登记的单数敏感
/// 形式；`monkeys`、`authors`、`bypasses` 等良性词即使去后缀也不会命中敏感表。
fn singular_segment(segment: &[u8]) -> Option<&[u8]> {
    if segment.len() >= 4
        && segment.ends_with(b"s")
        && !segment.ends_with(b"ss")
        && !PLAIN_WORD_SEGMENTS.contains(&segment)
    {
        segment.strip_suffix(b"s")
    } else {
        None
    }
}

fn exact_key_is_sensitive(form: &[u8], include_structured: bool) -> bool {
    let matches = |candidate: &[u8]| {
        EXACT_SENSITIVE_KEYS.contains(&candidate)
            && (include_structured || !STRUCTURED_ONLY_SEGMENTS.contains(&candidate))
    };
    matches(form) || (form.ends_with(b"s") && singular_segment(form).is_some_and(matches))
}

fn segment_is_sensitive(segment: &[u8], include_structured: bool) -> bool {
    let matches = |candidate: &[u8]| {
        SENSITIVE_SEGMENTS.contains(&candidate)
            && (include_structured || !STRUCTURED_ONLY_SEGMENTS.contains(&candidate))
    };
    matches(segment) || (segment.ends_with(b"s") && singular_segment(segment).is_some_and(matches))
}

fn form_is_sensitive(form: &[u8], include_structured: bool) -> bool {
    if exact_key_is_sensitive(form, include_structured) {
        return true;
    }
    let mut has_sensitive = false;
    let mut last: &[u8] = b"";
    for segment in form.split(|&byte| byte == b'_') {
        if segment.is_empty() {
            continue;
        }
        if segment_is_sensitive(segment, include_structured) {
            has_sensitive = true;
        }
        last = segment;
    }
    if !has_sensitive {
        // 长凭据词根支持子串命中复合键名；普通英文词段（如 `secretary`）排除。
        'segments: for segment in form.split(|&byte| byte == b'_') {
            if segment.is_empty() || PLAIN_WORD_SEGMENTS.contains(&segment) {
                continue;
            }
            for root in SUBSTRING_SENSITIVE_ROOTS {
                if contains_subslice(segment, root) {
                    has_sensitive = true;
                    break 'segments;
                }
            }
        }
    }
    if !has_sensitive {
        return false;
    }
    // token_count / secret_count / key_count / credential_count 等统计字段
    // 是普通业务计数，不按凭据处理。
    last != b"count"
}

fn is_sensitive_key_inner(key: &str, include_structured: bool) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !contains_sensitive_marker(key_letter_mask(bytes)) {
        return false;
    }
    let all_caps = bytes.iter().all(|byte| !byte.is_ascii_lowercase());
    if bytes.len() <= STACK_KEY_BYTES {
        let mut simple = [0_u8; STACK_KEY_BYTES];
        let simple_len = simple_key_bytes(bytes, &mut simple);
        let mut normalized = [0_u8; STACK_KEY_BYTES * 2];
        let normalized_len = normalize_key_bytes(bytes, &mut normalized);
        let normalized = &normalized[..normalized_len];
        if form_is_count(normalized, all_caps) {
            return false;
        }
        return form_is_sensitive(normalized, include_structured)
            || form_is_sensitive(&simple[..simple_len], include_structured);
    }
    let simple = key.to_ascii_lowercase().replace('-', "_");
    let normalized = normalize_key(key);
    if form_is_count(normalized.as_bytes(), all_caps) {
        return false;
    }
    form_is_sensitive(normalized.as_bytes(), include_structured)
        || form_is_sensitive(simple.as_bytes(), include_structured)
}

/// 判断结构化键名是否属于敏感字段（JSON 对象键、Agent 工具输出、插件配置）。
///
/// 支持 snake_case / kebab-case / camelCase / PascalCase，并同时检查归一化
/// 形式与仅小写化的简单形式，覆盖 `APIkey`、`tokeN`、`用户Token`、`用户token`
/// 等非常规大小写形态；`headers` / `header` / `body` / `bodies` 及其复合键
/// （`requestHeaders`、`responseBody`、`request_header`、`responseBodies`）也按
/// 结构化敏感键处理；保留 `token_count` / `secret_count` /
/// `key_count` 计数白名单，避免误脱敏普通业务字段。
#[must_use]
pub fn is_sensitive_key(key: &str) -> bool {
    is_sensitive_key_inner(key, true)
}

/// 判断自由文本中的非引号键名是否属于敏感字段（`key=value` / `header: value`）。
///
/// 覆盖全部凭据词段（含 `pin`、`otp`、`jwt`、`pwd`、`pass`、`auth`、`sig`、
/// `signature`、`cookie`、`authorization` 等），但排除裸 `body` / `bodies` /
/// `header` / `headers` 及 `requestHeaders` / `responseBody` /
/// `request_header` / `responseBodies` 等结构化键段，避免把日志中的
/// `body=hello`、`headers: 2`、`header: 2`、`bodies=2` 过度脱敏。
#[must_use]
pub fn is_sensitive_text_key(key: &str) -> bool {
    is_sensitive_key_inner(key, false)
}

/// 判断路径起点前的字符是否属于允许的边界（开头、空白、引号或左括号）。
fn is_embedded_path_boundary(previous: Option<char>) -> bool {
    previous.is_none_or(|character| {
        character.is_whitespace() || matches!(character, '\'' | '"' | '(' | '[' | '{' | '<')
    })
}

/// 判断键名是否包含 `private` 词段（如 `private`、`isPrivate`、`private_data`）。
///
/// 将展示字符串中内嵌的宿主绝对路径、Windows 盘符路径与 `file://` URL 替换为
/// [`REDACTED`]，只保留路径之前的安全文本前缀。
///
/// 用于下载器/种子/根目录等外部可控名称的输出脱敏：无论路径出现在开头还是
/// 内嵌在名称中间（例如 `x /Users/alice/secret.mkv` 或
/// `file:///Users/alice/secret.mkv`），都绝不让绝对路径出现在响应中。
/// 仅把位于开头或空白/引号/左括号之后的 `/`、`\` 与盘符视为路径起点，
/// 因此 `AC/DC`、`24/7`、`foo/bar` 这类普通名称不会被误脱敏。
#[must_use]
pub fn redact_embedded_paths(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut cut = raw.len();
    let mut previous: Option<char> = None;
    for (index, character) in raw.char_indices() {
        if matches!(character, '/' | '\\') && is_embedded_path_boundary(previous) {
            cut = index;
            break;
        }
        if character.is_ascii_alphabetic()
            && is_embedded_path_boundary(previous)
            && bytes.get(index + 1) == Some(&b':')
            && matches!(bytes.get(index + 2), Some(b'/' | b'\\'))
        {
            cut = index;
            break;
        }
        previous = Some(character);
    }
    let lowercase = raw.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(relative) = lowercase[search_from..].find("file://") {
        let position = search_from + relative;
        // 避免把 `profile://` 之类的普通单词尾部当成 `file://`。
        let boundary = raw[..position]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_alphanumeric());
        if boundary {
            if position < cut {
                cut = position;
            }
            break;
        }
        search_from = position + "file://".len();
    }
    if cut >= raw.len() {
        return raw.to_owned();
    }
    let prefix = raw[..cut].trim_end();
    if prefix.is_empty() {
        REDACTED.to_owned()
    } else {
        format!("{prefix} {REDACTED}")
    }
}

/// 该词段仅用于结构化输出/配置的按值判定：布尔值与 `null` 作为普通标志保留，
/// 字符串、对象、数组等非布尔载荷按敏感值脱敏。凭据键（如 `private_key`）
/// 仍由 [`is_sensitive_key`] 独立判定。
#[must_use]
pub fn has_private_segment(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let normalized = normalize_key(key);
    if normalized.split('_').any(|segment| segment == "private") {
        return true;
    }
    let simple = key.to_ascii_lowercase().replace('-', "_");
    simple.split('_').any(|segment| segment == "private")
}

#[cfg(test)]
mod tests {
    use super::{
        EXACT_SENSITIVE_KEYS, PLAIN_WORD_SEGMENTS, REDACTED, SENSITIVE_SEGMENTS,
        SUBSTRING_SENSITIVE_ROOTS, contains_sensitive_marker, has_private_segment,
        is_sensitive_key, is_sensitive_text_key, key_letter_mask, normalize_key,
        redact_embedded_paths,
    };

    #[test]
    fn normalizes_snake_kebab_camel_and_pascal_case() {
        assert_eq!(normalize_key("accessToken"), "access_token");
        assert_eq!(normalize_key("x-api-key"), "x_api_key");
        assert_eq!(normalize_key("APIKey"), "api_key");
        assert_eq!(normalize_key("APIkey"), "ap_ikey");
        assert_eq!(normalize_key("用户Token"), "用户_token");
        assert_eq!(normalize_key("用户token"), "用户_token");
        assert_eq!(normalize_key("étoken"), "é_token");
        assert_eq!(normalize_key("password"), "password");
    }

    #[test]
    fn detects_camel_case_and_irregular_casing_sensitive_keys() {
        for key in [
            "apiKey",
            "accessToken",
            "refreshToken",
            "secretKey",
            "privateKey",
            "private_key",
            "privatekey",
            "PRIVATEKEY",
            "clientSecret",
            "xApiKey",
            "deviceKey",
            "passkey",
            "APIkey",
            "AUTHkey",
            "PASSkey",
            "tokeN",
            "secreT",
            "keY",
            "apikeY",
            "用户Token",
            "用户token",
            "éToken",
            "étoken",
            "key",
            "headers",
            "body",
            "requestHeaders",
            "responseBody",
            "apiSig",
            "webhookSignature",
            "pin",
            "otp",
            "jwt",
            "pwd",
            "pass",
            "auth",
            "device_key",
            "access-key",
            "signing_key",
            "api_key",
            "x_api_key",
            "access_token",
            "client_secret",
            "secret",
            "token",
            "passwd",
            "cookie",
            "authorization",
            "credential",
            "authkey",
            "apikey",
            "sig",
            "signature",
            "password",
            "mytoken",
            "clientsecret",
            "dbpassword",
            "csrftoken",
            "cookiecloud",
            "myauthkey",
            "servicecredential",
            "myapikey",
            "mypasskey",
            "credentials",
            "authorizations",
            "myauthorization",
            "tokencount",
            "secretaccount",
            "TOKENACCOUNT",
            "TOKEN_ACCOUNT",
            "SECRET_ACCOUNT",
            "TOKEN_DISCOUNT",
        ] {
            assert!(is_sensitive_key(key), "{key} must be sensitive");
        }
    }

    #[test]
    fn keeps_counts_and_plain_words_visible() {
        for key in [
            "token_count",
            "secret_count",
            "key_count",
            "keys_count",
            "tokens_count",
            "credential_count",
            "keysCount",
            "tokensCount",
            "pass_count",
            "mytoken_count",
            "headers_count",
            "tokenCount",
            "secretCount",
            "keyCount",
            "TOKENCOUNT",
            "SECRETCOUNT",
            "KEYSCOUNT",
            "TOKENSCOUNT",
            "MYTOKENCOUNT",
            "KEYCOUNT",
            "secretary",
            "secretaries",
            "secretarial",
            "secretive",
            "secretly",
            "tokenizer",
            "tokenizers",
            "tokenize",
            "tokenized",
            "tokenizing",
            "tokenization",
            "cookiecutter",
            "monkey",
            "monkeys",
            "turkey",
            "turkeys",
            "keyboard",
            "keyboards",
            "author",
            "authors",
            "bypass",
            "bypasses",
            "design",
            "designs",
            "assign",
            "assigns",
            "opinion",
            "opinions",
            "somebody",
            "displayName",
            "title",
            "url",
            "safe",
            "signal",
            "private",
            "private_data",
            "private_network",
        ] {
            assert!(!is_sensitive_key(key), "{key} must stay visible");
            assert!(
                !is_sensitive_text_key(key),
                "{key} must stay visible in free text"
            );
        }
        assert!(is_sensitive_key("safeKeyName"));
        assert!(is_sensitive_key("privateKey"));
        assert!(is_sensitive_key("private_key"));
        assert!(is_sensitive_key("privatekey"));
        assert!(!is_sensitive_key(""));
    }

    #[test]
    fn plural_sensitive_keys_redact_and_benign_plurals_stay_visible() {
        for key in [
            "keys",
            "tokens",
            "secrets",
            "passwords",
            "credentials",
            "api_keys",
            "apiKeys",
            "APIKeys",
            "x_api_keys",
            "private_keys",
            "privateKeys",
            "access_keys",
            "accessKeys",
            "signing_keys",
            "signingKeys",
            "device_keys",
            "deviceKeys",
            "accessTokens",
            "refreshTokens",
            "clientSecrets",
        ] {
            assert!(is_sensitive_key(key), "{key} must be sensitive");
            assert!(is_sensitive_text_key(key), "{key} must be text-sensitive");
        }

        for key in [
            "monkey",
            "monkeys",
            "turkey",
            "turkeys",
            "keyboard",
            "keyboards",
            "author",
            "authors",
            "bypass",
            "bypasses",
            "secretary",
            "secretaries",
            "tokenizer",
            "tokenizers",
            "somebody",
            "opinion",
            "opinions",
            "design",
            "designs",
            "assign",
            "assigns",
        ] {
            assert!(!is_sensitive_key(key), "{key} must stay visible");
            assert!(
                !is_sensitive_text_key(key),
                "{key} must stay visible in free text"
            );
        }

        // 结构化专属词段的复数形态仍只在结构化键中敏感。
        assert!(is_sensitive_key("bodys"));
        assert!(!is_sensitive_text_key("bodys"));
        assert!(is_sensitive_key("request_bodys"));
        assert!(!is_sensitive_text_key("request_bodys"));
    }

    #[test]
    fn separates_structured_keys_from_free_text_keys() {
        for key in [
            "headers",
            "header",
            "body",
            "bodies",
            "requestHeaders",
            "request_header",
            "responseBody",
            "responseBodies",
            "request_headers",
            "response_body",
        ] {
            assert!(is_sensitive_key(key), "{key} must be structured-sensitive");
            assert!(
                !is_sensitive_text_key(key),
                "{key} must stay visible in free text"
            );
        }
        for key in [
            "api_key",
            "accessToken",
            "pin",
            "otp",
            "jwt",
            "pwd",
            "pass",
            "auth",
            "sig",
            "signature",
            "cookie",
            "authorization",
            "credential",
            "private_key",
            "privatekey",
            "password",
        ] {
            assert!(is_sensitive_text_key(key), "{key} must be text-sensitive");
        }
        assert!(!is_sensitive_text_key("body"));
        assert!(!is_sensitive_text_key("bodies"));
        assert!(!is_sensitive_text_key("header"));
        assert!(!is_sensitive_text_key("headers"));
    }

    #[test]
    fn header_and_bodies_are_structured_only_sensitive_keys() {
        // 结构化键（含复数 bodies 与单数 header 及其 camelCase/snake_case 复合形态）
        // 必须整体按敏感处理。
        for key in [
            "bodies",
            "request_bodies",
            "responseBodies",
            "header",
            "request_header",
            "requestHeader",
            "responseHeaders",
        ] {
            assert!(is_sensitive_key(key), "{key} must be sensitive");
            assert!(
                !is_sensitive_text_key(key),
                "{key} must stay visible in free text"
            );
        }
        // 自由文本判定绝不能被这些结构化词段放大，避免 `body=hello`、
        // `header: 2` 之类普通日志被误脱敏。
        for key in ["bodies", "header", "body", "headers"] {
            assert!(
                !is_sensitive_text_key(key),
                "{key} must stay visible in free text"
            );
        }
    }

    #[test]
    fn marker_masks_cover_every_sensitive_segment_and_exact_key() {
        for segment in SENSITIVE_SEGMENTS {
            let key = std::str::from_utf8(segment).expect("segment must be UTF-8");
            assert!(
                contains_sensitive_marker(key_letter_mask(segment)),
                "segment missing from SENSITIVE_MARKER_MASKS: {key}"
            );
            assert!(is_sensitive_key(key), "segment not sensitive: {key}");
        }
        for key in EXACT_SENSITIVE_KEYS {
            let key = std::str::from_utf8(key).expect("exact key must be UTF-8");
            assert!(
                contains_sensitive_marker(key_letter_mask(key.as_bytes())),
                "exact key missing from SENSITIVE_MARKER_MASKS: {key}"
            );
            assert!(is_sensitive_key(key), "exact key not sensitive: {key}");
        }
    }

    #[test]
    fn substring_roots_are_covered_by_marker_masks_and_plain_words_stay_visible() {
        for root in SUBSTRING_SENSITIVE_ROOTS {
            let key = std::str::from_utf8(root).expect("root must be UTF-8");
            assert!(
                contains_sensitive_marker(key_letter_mask(root)),
                "root missing from SENSITIVE_MARKER_MASKS: {key}"
            );
        }
        for word in PLAIN_WORD_SEGMENTS {
            let key = std::str::from_utf8(word).expect("plain word must be UTF-8");
            assert!(
                !is_sensitive_key(key),
                "plain word must stay visible: {key}"
            );
            assert!(
                !is_sensitive_text_key(key),
                "plain word must stay visible in free text: {key}"
            );
        }
    }

    #[test]
    fn detects_private_segments_for_value_aware_redaction() {
        for key in [
            "private",
            "PRIVATE",
            "isPrivate",
            "private_data",
            "private-network",
            "user_private",
            "private_key",
        ] {
            assert!(
                has_private_segment(key),
                "{key} must carry a private segment"
            );
        }
        for key in ["privatekey", "privatization", "privateer", ""] {
            assert!(
                !has_private_segment(key),
                "{key} must not carry a private segment"
            );
        }
    }

    #[test]
    fn handles_keys_longer_than_stack_buffer() {
        let long_sensitive = format!("{}_access_token", "a".repeat(80));
        let long_visible = format!("{}_display_name", "a".repeat(80));
        assert!(is_sensitive_key(&long_sensitive));
        assert!(!is_sensitive_key(&long_visible));
    }

    #[test]
    fn redacts_embedded_absolute_paths_and_file_urls() {
        assert_eq!(
            redact_embedded_paths("x /Users/alice/secret.mkv"),
            format!("x {REDACTED}")
        );
        assert_eq!(
            redact_embedded_paths("file:///Users/alice/secret.mkv"),
            REDACTED
        );
        assert_eq!(
            redact_embedded_paths("x file:///Users/alice/secret.mkv"),
            format!("x {REDACTED}")
        );
        assert_eq!(
            redact_embedded_paths(r"C:\Users\alice\secret.mkv"),
            REDACTED
        );
        assert_eq!(redact_embedded_paths("Show: S01E02"), "Show: S01E02");
    }

    #[test]
    fn embedded_path_detection_requires_a_path_boundary() {
        assert_eq!(redact_embedded_paths("AC/DC"), "AC/DC");
        assert_eq!(redact_embedded_paths("24/7"), "24/7");
        assert_eq!(redact_embedded_paths("foo/bar"), "foo/bar");
        assert_eq!(
            redact_embedded_paths("profile://avatar"),
            "profile://avatar"
        );
        assert_eq!(redact_embedded_paths("/Users/alice/secret.mkv"), REDACTED);
        assert_eq!(
            redact_embedded_paths("\"/Users/a/b\""),
            format!("\" {REDACTED}")
        );
        assert_eq!(
            redact_embedded_paths("(/Users/a/b)"),
            format!("( {REDACTED}")
        );
        assert_eq!(
            redact_embedded_paths(r"x C:\Users\alice\secret.mkv"),
            format!("x {REDACTED}")
        );
        assert_eq!(
            redact_embedded_paths("FILE:///Users/alice/secret.mkv"),
            REDACTED
        );
        assert_eq!(
            redact_embedded_paths("x file:///Users/alice/secret.mkv"),
            format!("x {REDACTED}")
        );
    }
}
