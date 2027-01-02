//! MCP 内置工具执行器（严格绑定 Key 所属用户上下文，输出统一脱敏）。

use std::str::FromStr;

use omni_clients::{MediaScraper, MediaSources};
use omni_core::{MediaType, has_private_segment, is_sensitive_key, normalize_key};
use omni_engine::{
    CleanOrphansRequest, DeleteItemRequest, DeleteMode, DownloadService, IdentifyRequest,
    LibrarySafetyError, LibrarySafetyService, LiveDownloadQuery, MAX_SCRAPE_TASKS,
    MediaSearchQuery, PriorityProfileRules, ResourceFilter, ScrapeError, ScrapeOptions,
    ScrapeService, ScrapeStorageMode, SearchEngine, SearchQuery, SearchSort, SearchSortBy,
    SortOrder, SubmitDownloadInput, SubscribeError, SubscriptionService, filter_and_sort,
    parse_hdr_format_list, parse_keyword_list, parse_priority_profile_rules, parse_resolution_list,
    parse_video_source_list,
};
use omni_music::{MusicSearchKind, MusicService};
use omni_storage::{
    DownloadStatus, NewSubscription, PriorityProfileRepo, StorageError, SubscriptionStatus,
    TransferRecordRepo, TransferStatus, User,
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

/// 工具执行错误：区分参数错误（JSON-RPC -32602）与执行错误（isError=true）。
#[derive(Debug)]
pub(crate) enum ToolError {
    InvalidParams(String),
    Execution(String),
}

/// MCP 工具执行上下文。
#[derive(Clone)]
pub struct McpContext {
    /// 共享媒体刮削器。
    pub scraper: MediaScraper,
    /// 聚合搜索引擎。
    pub search: SearchEngine,
    /// 下载服务。
    pub downloads: DownloadService,
    /// 订阅服务。
    pub subscriptions: SubscriptionService,
    /// 文件转移记录仓储。
    pub transfers: TransferRecordRepo,
    /// 音乐服务。
    pub music: MusicService,
    /// 资源优先级方案仓储。
    pub priority_profiles: PriorityProfileRepo,
    /// 独立原地影视刮削服务。
    pub scrape: ScrapeService,
    /// 媒体库安全删除/孤儿巡检服务。
    pub library_safety: LibrarySafetyService,
}

fn truncate_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect()
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: &Value) -> Result<T, ToolError> {
    serde_json::from_value(args.clone()).map_err(|error| {
        if error.to_string().starts_with("unknown field") {
            ToolError::InvalidParams("invalid arguments: unknown field".to_owned())
        } else {
            ToolError::InvalidParams("invalid arguments: schema mismatch".to_owned())
        }
    })
}

async fn load_profile_rules(
    ctx: &McpContext,
    profile_id: Option<i64>,
) -> Result<Option<PriorityProfileRules>, ToolError> {
    let record = match profile_id {
        Some(id) => {
            if id <= 0 {
                return Err(ToolError::InvalidParams(
                    "profile_id must be a positive integer".to_owned(),
                ));
            }
            match ctx
                .priority_profiles
                .get_by_id(id)
                .await
                .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 256)))?
            {
                Some(record) => Some(record),
                None => {
                    return Err(ToolError::InvalidParams(
                        "profile_id does not exist".to_owned(),
                    ));
                }
            }
        }
        None => ctx
            .priority_profiles
            .get_default()
            .await
            .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 256)))?,
    };
    let Some(record) = record else {
        return Ok(None);
    };
    parse_priority_profile_rules(&record.rules_json)
        .map(Some)
        .map_err(|error| {
            ToolError::Execution(truncate_text(
                &format!("priority profile rules are invalid: {error}"),
                256,
            ))
        })
}

fn parse_media_type(raw: &str) -> Result<MediaType, ToolError> {
    MediaType::from_str(raw).map_err(|_| ToolError::InvalidParams("invalid media_type".to_owned()))
}

fn validate_positive_text(field: &str, raw: &str, max_chars: usize) -> Result<String, ToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        return Err(ToolError::InvalidParams(format!(
            "{field} must be 1..={max_chars} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ToolError::InvalidParams(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_text(
    field: &str,
    raw: Option<&str>,
    max_bytes: usize,
) -> Result<Option<String>, ToolError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes {
        return Err(ToolError::InvalidParams(format!(
            "{field} must be at most {max_bytes} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ToolError::InvalidParams(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_positive_id(field: &str, raw: Option<i64>) -> Result<Option<i64>, ToolError> {
    if let Some(id) = raw {
        if id <= 0 {
            return Err(ToolError::InvalidParams(format!(
                "{field} must be a positive integer"
            )));
        }
    }
    Ok(raw)
}

fn validate_tags(raw: Option<Vec<String>>) -> Result<Option<Vec<String>>, ToolError> {
    let Some(tags) = raw else {
        return Ok(None);
    };
    if tags.len() > 64 {
        return Err(ToolError::InvalidParams(
            "tags must contain at most 64 entries".to_owned(),
        ));
    }
    let mut result = Vec::with_capacity(tags.len());
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 128 {
            return Err(ToolError::InvalidParams(
                "each tag must be 1..=128 characters".to_owned(),
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(ToolError::InvalidParams(
                "tags must not contain control characters".to_owned(),
            ));
        }
        if trimmed.contains(',') {
            return Err(ToolError::InvalidParams(
                "tags must not contain commas".to_owned(),
            ));
        }
        if !result.iter().any(|existing: &String| existing == trimmed) {
            result.push(trimmed.to_owned());
        }
    }
    Ok(Some(result))
}

fn validate_limit(field: &str, raw: Option<u64>) -> Result<Option<u64>, ToolError> {
    const MAX_SPEED_LIMIT: u64 = i32::MAX as u64 - 1;
    if let Some(limit) = raw {
        if limit > MAX_SPEED_LIMIT {
            return Err(ToolError::InvalidParams(format!(
                "{field} must be at most {MAX_SPEED_LIMIT}"
            )));
        }
    }
    Ok(raw)
}

fn is_path_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    matches!(
        normalized.as_str(),
        "path"
            | "file_path"
            | "full_path"
            | "current_path"
            | "save_path"
            | "download_path"
            | "local_path"
            | "source_path"
            | "target_path"
            | "source_dir"
            | "target_dir"
            | "root"
            | "host"
            | "hostname"
            | "host_name"
            | "directory"
            | "dir"
    )
}

const SAFE_PATH_SEGMENTS: [&str; 19] = [
    "api", "v1", "v2", "services", "hooks", "hook", "webhooks", "webhook", "notify", "send",
    "cgi-bin", "file", "files", "download", "upload", "messages", "message", "bot", "r",
];

fn redact_url_object(url: &mut Url, magnet: bool) {
    if magnet {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| {
                let lower = key.to_ascii_lowercase();
                if lower == "tr" || lower == "xs" || value.contains("://") {
                    (key.into_owned(), omni_core::REDACTED.to_owned())
                } else {
                    (key.into_owned(), value.into_owned())
                }
            })
            .collect();
        url.query_pairs_mut().clear().extend_pairs(
            pairs
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        return;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let segments: Vec<String> = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let safe_first = segments
        .first()
        .is_some_and(|segment| SAFE_PATH_SEGMENTS.contains(&segment.as_str()));
    let redacted_path = match segments.first() {
        None => "/".to_owned(),
        Some(_) if safe_first && segments.len() == 1 => format!("/{}", segments[0]),
        Some(_) if safe_first => format!("/{}/{}", segments[0], omni_core::REDACTED),
        Some(_) => format!("/{}", omni_core::REDACTED),
    };
    url.set_path(&redacted_path);
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| {
            (
                key.into_owned(),
                if value.is_empty() {
                    String::new()
                } else {
                    omni_core::REDACTED.to_owned()
                },
            )
        })
        .collect();
    if !pairs.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(
            pairs
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
    } else if url.query().is_some() {
        url.set_query(None);
    }
    if url.fragment().is_some() {
        url.set_fragment(Some(omni_core::REDACTED));
    }
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

/// 返回 URL 前缀（含 `://` 或 `magnet:`）的字节长度；非 URL 返回 0。
fn url_prefix_len(bytes: &[u8]) -> usize {
    if bytes.first().is_none_or(|byte| !byte.is_ascii_alphabetic()) {
        return 0;
    }
    if starts_with_ignore_ascii_case(bytes, b"magnet:") {
        return 7;
    }
    let mut index = 0_usize;
    while index < bytes.len() && index < 32 {
        let byte = bytes[index];
        let valid = if index == 0 {
            byte.is_ascii_alphabetic()
        } else {
            byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
        };
        if !valid {
            break;
        }
        index += 1;
    }
    if index > 0 && index + 3 <= bytes.len() && &bytes[index..index + 3] == b"://" {
        index + 3
    } else {
        0
    }
}

fn redact_url_text(raw: &str) -> String {
    const MAX_URL_PARSE_BYTES: usize = 16 * 1024;
    let bytes = raw.as_bytes();
    let magnet = starts_with_ignore_ascii_case(bytes, b"magnet:");
    if url_prefix_len(bytes) > 0 {
        if raw.len() > MAX_URL_PARSE_BYTES {
            return omni_core::REDACTED.to_owned();
        }
        let parsed = Url::parse(raw).or_else(|_| Url::parse(&raw.replace(' ', "%20")));
        let Ok(mut url) = parsed else {
            return omni_core::REDACTED.to_owned();
        };
        redact_url_object(&mut url, magnet);
        return url.to_string();
    }
    raw.to_owned()
}

fn is_path_boundary(previous: Option<char>) -> bool {
    previous.is_none_or(|character| {
        character.is_whitespace()
            || matches!(
                character,
                '`' | '"'
                    | '\''
                    | '‘'
                    | '’'
                    | '“'
                    | '”'
                    | '='
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | ','
                    | ';'
                    | '；'
                    | ':'
                    | '|'
                    | '：'
                    | '，'
                    | '。'
                    | '（'
                    | '）'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '、'
            )
    })
}

fn is_path_terminator(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '`' | '"'
                | '\''
                | '‘'
                | '’'
                | '“'
                | '”'
                | '<'
                | '>'
                | ')'
                | ']'
                | '}'
                | ','
                | ';'
                | '；'
                | '|'
        )
}

fn path_closing_delimiter(previous: Option<char>) -> Option<char> {
    match previous {
        Some('`') => Some('`'),
        Some('"') => Some('"'),
        Some('\'') => Some('\''),
        Some('‘') => Some('’'),
        Some('“') => Some('”'),
        Some('(') => Some(')'),
        Some('[') => Some(']'),
        Some('{') => Some('}'),
        Some('<') => Some('>'),
        _ => None,
    }
}

/// 在空白之后的 64 字节有界窗口内寻找后续路径分隔符；遇到换行/分号即中止。
/// 用于区分目录名内部空格（`My Documents/`）与叶子文件名后的普通句子。
fn has_later_path_separator(text: &str, start: usize) -> bool {
    let mut consumed = 0_usize;
    for character in text[start..].chars() {
        if consumed >= 64 {
            break;
        }
        if matches!(character, '\r' | '\n' | ';' | '；') {
            return false;
        }
        if matches!(character, '/' | '\\') {
            return true;
        }
        consumed += character.len_utf8();
    }
    false
}

fn separator_follows(text: &str, next_index: usize) -> bool {
    text[next_index..]
        .chars()
        .next()
        .is_none_or(char::is_whitespace)
}

/// 判断 URL 扫描中遇到的 `]`/`)`/`}`/`'` 是否是包裹 URL 的外层闭合符：
/// 其后为末尾、空白、ASCII 控制字符或常见外层闭合/分隔符时停止；
/// 否则视为 URL 值内部的延续字符继续扫描。
fn closes_outer_url_delimiter(bytes: &[u8], end: usize) -> bool {
    match bytes.get(end + 1) {
        None => true,
        Some(&next) => {
            next.is_ascii_whitespace()
                || next.is_ascii_control()
                || matches!(
                    next,
                    b',' | b';' | b'"' | b'\'' | b')' | b'}' | b']' | b'<' | b'>' | b'|'
                )
        }
    }
}

/// 跳过 URL 顶层连续 `]`/`)`/`}` 闭合符：若其后为末尾、空白、ASCII 控制字符或
/// 常见外层闭合/分隔符，则整段均为包裹 URL 的外层标点，返回 `None`；
/// 否则返回延续字符位置，由调用方一次性跳过整段闭合符，避免逐字节重复前瞻。
fn skip_outer_url_closers(bytes: &[u8], start: usize) -> Option<usize> {
    let mut probe = start;
    while matches!(bytes.get(probe), Some(b']' | b')' | b'}')) {
        probe += 1;
    }
    match bytes.get(probe) {
        None => None,
        Some(&next) => {
            if next.is_ascii_whitespace()
                || next.is_ascii_control()
                || matches!(next, b',' | b';' | b'"' | b'\'' | b'<' | b'>' | b'|')
            {
                None
            } else {
                Some(probe)
            }
        }
    }
}

fn single_quote_can_close(text: &str, next_index: usize) -> bool {
    text[next_index..]
        .chars()
        .next()
        .is_none_or(|character| !(character.is_alphanumeric() || character == '_'))
}

fn path_char_ok(bytes: &[u8], text: &str, offset: usize) -> bool {
    let Some(&byte) = bytes.get(offset) else {
        return false;
    };
    let character = if byte < 0x80 {
        char::from(byte)
    } else {
        text[offset..].chars().next().unwrap_or_default()
    };
    !character.is_whitespace()
        && !character.is_control()
        && character != '/'
        && !is_path_terminator(character)
}

fn redact_host_paths(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut copied = 0_usize;
    let mut index = 0_usize;
    let mut previous: Option<char> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        let slash_candidate = byte == b'/'
            && match next {
                None => false,
                Some(next) if next < 0x80 => {
                    let next_char = char::from(next);
                    next == b'/'
                        || (!next_char.is_whitespace() && !next_char.is_control() && next != b'/')
                }
                Some(_) => true,
            };
        let candidate = slash_candidate
            || byte == b'~'
            || (byte == b'\\' && next == Some(b'\\'))
            || (byte.is_ascii_alphabetic() && next == Some(b':'));
        if candidate && is_path_boundary(previous) {
            let rest = &text[index..];
            let windows_drive = rest.len() >= 3
                && rest.as_bytes()[0].is_ascii_alphabetic()
                && rest.as_bytes()[1] == b':'
                && matches!(rest.as_bytes()[2], b'\\' | b'/');
            let unc_path = rest.starts_with("\\\\");
            let positive_unc = rest.starts_with("//")
                && !matches!(previous, Some(':'))
                && path_char_ok(bytes, text, index + 2);
            let unix_path = rest.starts_with('/') && path_char_ok(bytes, text, index + 1);
            let tilde_path = rest.starts_with("~/");
            if windows_drive || unc_path || positive_unc || unix_path || tilde_path {
                let start = index;
                let closing = path_closing_delimiter(previous);
                while index < bytes.len() {
                    let character = text[index..].chars().next().unwrap_or_default();
                    if character.is_control() {
                        break;
                    }
                    if let Some(expected) = closing {
                        if character == expected {
                            if expected == '\'' && !single_quote_can_close(text, index + 1) {
                                index += character.len_utf8();
                                continue;
                            }
                            break;
                        }
                        if matches!(expected, '"' | '\'') && character == '\\' {
                            index += character.len_utf8();
                            if index < bytes.len() {
                                let escaped = text[index..].chars().next().unwrap_or_default();
                                index += escaped.len_utf8();
                            }
                            continue;
                        }
                    } else if character == '|'
                        || (matches!(character, ',' | ';' | '；')
                            && separator_follows(text, index + character.len_utf8()))
                        || (character == ' '
                            && !has_later_path_separator(text, index + character.len_utf8()))
                    {
                        break;
                    }
                    index += character.len_utf8();
                }
                if index > start {
                    output.push_str(&text[copied..start]);
                    output.push_str(omni_core::REDACTED);
                    copied = index;
                    previous = text[..index].chars().next_back();
                    continue;
                }
            }
        }
        if byte < 0x80 {
            previous = Some(char::from(byte));
            index += 1;
        } else {
            let character = text[index..].chars().next().unwrap_or_default();
            previous = Some(character);
            index += character.len_utf8();
        }
    }
    output.push_str(&text[copied..]);
    output
}

fn sanitize_string(raw: &str) -> String {
    // 先扫描宿主机路径（含带空格路径，避免凭据值扫描在空格处截断后泄漏路径
    // 后缀），再做通用凭据模式脱敏（任意字符串中的 x-api-key:/api-key= 等），
    // 最后做 URL 扫描；最终输出不会再包含原始凭据或路径。
    let path_redacted = redact_host_paths(raw);
    let pre_redacted = omni_clients::redact_secrets_in_text(&path_redacted);
    let raw = pre_redacted.as_str();
    let bytes = raw.as_bytes();
    let mut output = String::with_capacity(raw.len());
    let mut cursor = 0_usize;
    let mut copied = 0_usize;
    while cursor < bytes.len() {
        if !bytes[cursor].is_ascii_alphabetic() {
            cursor += 1;
            continue;
        }
        let prefix_len = url_prefix_len(&bytes[cursor..]);
        if prefix_len > 0 {
            let start = cursor;
            let mut end = cursor + prefix_len;
            let mut bracket_depth = 0_usize;
            while end < bytes.len() {
                let byte = bytes[end];
                if byte < 0x80 {
                    if byte.is_ascii_control() {
                        break;
                    }
                    match byte {
                        b'"' | b'<' | b'>' | b'|' => break,
                        b']' | b')' | b'}' => {
                            // URL 内部 `[...]` 中的 `]`/`)`/`}` 属于值本身；
                            // 顶层连续闭合符后若仍是 URL 延续字符则整段跳过，
                            // 否则整段视为包裹 URL 的外层标点并停止。
                            if byte == b']' && bracket_depth > 0 {
                                bracket_depth -= 1;
                                end += 1;
                                continue;
                            }
                            if bracket_depth == 0 {
                                match skip_outer_url_closers(bytes, end) {
                                    Some(probe) => {
                                        end = probe;
                                        continue;
                                    }
                                    None => break,
                                }
                            }
                            end += 1;
                            continue;
                        }
                        b'\'' => {
                            // 单引号保持逐字节规则，避免把连续 `''` 与括号混在一起。
                            if bracket_depth == 0 && closes_outer_url_delimiter(bytes, end) {
                                break;
                            }
                            end += 1;
                            continue;
                        }
                        b',' | b';' => {
                            if separator_follows(raw, end + 1) {
                                break;
                            }
                            end += 1;
                            continue;
                        }
                        b'[' => {
                            bracket_depth = bracket_depth.saturating_add(1);
                            end += 1;
                            continue;
                        }
                        b' ' => {
                            let mut next = end + 1;
                            while next < bytes.len() && bytes[next] == b' ' {
                                next += 1;
                            }
                            if next >= bytes.len() {
                                break;
                            }
                            let next_byte = bytes[next];
                            let next_ok = if next_byte < 0x80 {
                                !next_byte.is_ascii_control()
                                    && !matches!(
                                        next_byte,
                                        b'"' | b'\'' | b'<' | b'>' | b')' | b'}' | b']'
                                    )
                            } else {
                                let next_character = raw[next..].chars().next().unwrap_or_default();
                                !next_character.is_control()
                                    && !matches!(
                                        next_character,
                                        '\'' | '‘' | '’' | '“' | '”' | '；'
                                    )
                            };
                            if !next_ok
                                || starts_with_ignore_ascii_case(&bytes[next..], b"HTTP/")
                                || !has_later_path_separator(raw, next)
                            {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                    continue;
                }
                let character = raw[end..].chars().next().unwrap_or_default();
                if character.is_control() || matches!(character, '‘' | '’' | '“' | '”' | '；')
                {
                    break;
                }
                if character == ' ' {
                    let mut next = end + character.len_utf8();
                    while next < bytes.len() && bytes[next] == b' ' {
                        next += 1;
                    }
                    if next >= bytes.len()
                        || !has_later_path_separator(raw, next)
                        || starts_with_ignore_ascii_case(&bytes[next..], b"HTTP/")
                    {
                        break;
                    }
                }
                end += character.len_utf8();
            }
            output.push_str(&raw[copied..start]);
            output.push_str(&redact_url_text(&raw[start..end]));
            copied = end;
            cursor = end;
            continue;
        }
        cursor += 1;
    }
    output.push_str(&raw[copied..]);
    output
}

/// 对工具错误文本做同样的内嵌 URL/路径脱敏（供 JSON-RPC 错误响应复用）。
#[must_use]
pub(crate) fn sanitize_tool_text(raw: &str) -> String {
    sanitize_string(raw)
}

/// 递归脱敏工具输出：所有字符串扫描并脱敏内嵌 URL、userinfo、路径 token、查询串、
/// fragment 与宿主机绝对路径；敏感键名归一化 `-`/`_` 后整体脱敏。凭据键（如
/// `private_key`）优先按敏感键整体脱敏，含 `private` 词段的普通键才按值区分：
/// 布尔标志（如 `private: true` / `isPrivate: false`）原样保留，非布尔、非 `null`
/// 载荷（字符串/对象/数组）脱敏为 `omni_core::REDACTED`。
#[must_use]
pub fn sanitize_tool_output(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut output = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                if is_sensitive_key(&key) {
                    // 敏感键优先于 `private` 布尔快路径：`private_key: true`
                    // 同样按凭据脱敏，与 `omni_core::is_sensitive_key` 文档一致。
                    if !item.is_null() {
                        output.insert(key, Value::String(omni_core::REDACTED.to_owned()));
                    }
                    continue;
                }
                let private_flag = has_private_segment(&key);
                if private_flag && item.is_boolean() {
                    // `private` / `isPrivate` 等布尔标志不是凭据，保留原值。
                    output.insert(key, item);
                    continue;
                }
                if is_path_key(&key) {
                    if !item.is_null() {
                        output.insert(key, Value::String(omni_core::REDACTED.to_owned()));
                    }
                    continue;
                }
                if private_flag {
                    if !item.is_null() {
                        output.insert(key, Value::String(omni_core::REDACTED.to_owned()));
                    } else {
                        output.insert(key, Value::Null);
                    }
                    continue;
                }
                output.insert(key, sanitize_tool_output(item));
            }
            Value::Object(output)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize_tool_output).collect()),
        Value::String(raw) => Value::String(sanitize_string(&raw)),
        other => other,
    }
}

fn serialize_sanitized<T: serde::Serialize>(value: &T) -> Result<Value, ToolError> {
    let encoded = serde_json::to_value(value)
        .map_err(|error| ToolError::Execution(format!("failed to serialize result: {error}")))?;
    Ok(sanitize_tool_output(encoded))
}

/// 刮削报告专用序列化：`target_path` 已由服务层保证为相对路径或展示名，不走
/// 通用路径键的一刀切替换，但仍对字段值执行凭据与宿主机绝对路径扫描脱敏；
/// 其余字段继续沿用 [`sanitize_tool_output`] 的严格规则。
fn serialize_scrape_report<T: serde::Serialize>(
    report: &T,
    target_path: &str,
) -> Result<Value, ToolError> {
    let encoded = serde_json::to_value(report)
        .map_err(|error| ToolError::Execution(format!("failed to serialize result: {error}")))?;
    let mut sanitized = sanitize_tool_output(encoded);
    if let Value::Object(map) = &mut sanitized {
        map.insert(
            "target_path".to_owned(),
            Value::String(sanitize_string(target_path)),
        );
    }
    Ok(sanitized)
}

fn map_scrape_tool_error(error: ScrapeError) -> ToolError {
    match error {
        ScrapeError::Busy => ToolError::Execution(format!(
            "刮削并发受限：最多允许 {MAX_SCRAPE_TASKS} 个任务同时运行，请稍后再试"
        )),
        other => ToolError::Execution(truncate_text(&other.to_string(), 512)),
    }
}

async fn recognize_media(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        path: Option<String>,
    }
    let args: Args = parse_args(args)?;
    let result = if let Some(path) = args.path.as_deref() {
        let path = validate_positive_text("path", path, 4096)?;
        ctx.scraper
            .recognize_path(&path)
            .await
            .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?
    } else {
        let Some(title) = args.title.as_deref() else {
            return Err(ToolError::InvalidParams(
                "title or path is required".to_owned(),
            ));
        };
        let title = validate_positive_text("title", title, 4096)?;
        let subtitle = args.subtitle.as_deref().unwrap_or("");
        if subtitle.chars().count() > 4096 || subtitle.chars().any(char::is_control) {
            return Err(ToolError::InvalidParams("subtitle is invalid".to_owned()));
        }
        ctx.scraper
            .recognize_title(&title, subtitle)
            .await
            .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?
    };
    serialize_sanitized(&result)
}

async fn search_media(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        page_size: Option<u32>,
        #[serde(default)]
        media_source: Option<String>,
        #[serde(default)]
        media_id: Option<String>,
    }
    let args: Args = parse_args(args)?;
    match (args.media_source.as_deref(), args.media_id.as_deref()) {
        (Some(source), Some(id)) => {
            let source = validate_positive_text("media_source", source, 64)?;
            let id = validate_positive_text("media_id", id, 128)?;
            let media_type = args
                .media_type
                .as_deref()
                .map(parse_media_type)
                .transpose()?;
            let type_hint = media_type.map(MediaType::as_str);
            let detail = ctx
                .scraper
                .detail(&source, &id, type_hint)
                .await
                .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?;
            serialize_sanitized(&detail)
        }
        (None, None) => {
            let Some(title) = args.title.as_deref() else {
                return Err(ToolError::InvalidParams(
                    "title or media_source + media_id is required".to_owned(),
                ));
            };
            let title = validate_positive_text("title", title, 4096)?;
            let page = args.page.unwrap_or(1).max(1);
            let page_size = args.page_size.unwrap_or(10).clamp(1, 50);
            let type_hint = args
                .media_type
                .as_deref()
                .map(parse_media_type)
                .transpose()?;
            let result = ctx
                .scraper
                .search_with_sources(
                    &title,
                    type_hint.map(MediaType::as_str),
                    page,
                    page_size,
                    MediaSources::all(),
                )
                .await
                .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?;
            serialize_sanitized(&result)
        }
        _ => Err(ToolError::InvalidParams(
            "media_source and media_id must be provided together".to_owned(),
        )),
    }
}

async fn search_torrents(ctx: &McpContext, user: &User, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        keyword: Option<String>,
        #[serde(default)]
        media_source: Option<String>,
        #[serde(default)]
        media_id: Option<String>,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        season: Option<u32>,
        #[serde(default)]
        site_ids: Option<Vec<i64>>,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        page_size: Option<u32>,
        #[serde(default)]
        profile_id: Option<i64>,
        #[serde(default)]
        resolution: Option<String>,
        #[serde(default)]
        exclude_resolution: Option<String>,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        exclude_source: Option<String>,
        #[serde(default)]
        hdr: Option<String>,
        #[serde(default)]
        exclude_hdr: Option<String>,
        #[serde(default)]
        free_only: Option<bool>,
        #[serde(default)]
        exclude_hr: Option<bool>,
        #[serde(default)]
        min_seeders: Option<i64>,
        #[serde(default)]
        min_size_gb: Option<f64>,
        #[serde(default)]
        max_size_gb: Option<f64>,
        #[serde(default)]
        include: Option<String>,
        #[serde(default)]
        exclude: Option<String>,
        #[serde(default)]
        sort_by: Option<String>,
        #[serde(default)]
        sort_order: Option<String>,
    }
    let args: Args = parse_args(args)?;
    let page = args.page.unwrap_or(1).max(1);
    let page_size = args.page_size.unwrap_or(20).clamp(1, 50);
    if let Some(site_ids) = &args.site_ids {
        if site_ids.len() > 64 {
            return Err(ToolError::InvalidParams(
                "site_ids cannot exceed 64".to_owned(),
            ));
        }
    }
    let media_type = args
        .media_type
        .as_deref()
        .map(parse_media_type)
        .transpose()?;
    // 先完成全部过滤/排序参数校验（非法输入不触发上游请求）。
    let profile = load_profile_rules(ctx, args.profile_id).await?;
    let mut filter = ResourceFilter::default();
    if let Some(raw) = args.resolution.as_deref() {
        filter.resolutions = parse_resolution_list(raw).map_err(ToolError::InvalidParams)?;
    }
    if let Some(raw) = args.exclude_resolution.as_deref() {
        filter.exclude_resolutions =
            parse_resolution_list(raw).map_err(ToolError::InvalidParams)?;
    }
    if let Some(raw) = args.source.as_deref() {
        filter.video_sources = parse_video_source_list(raw).map_err(ToolError::InvalidParams)?;
    }
    if let Some(raw) = args.exclude_source.as_deref() {
        filter.exclude_video_sources =
            parse_video_source_list(raw).map_err(ToolError::InvalidParams)?;
    }
    if let Some(raw) = args.hdr.as_deref() {
        filter.hdr_formats = parse_hdr_format_list(raw).map_err(ToolError::InvalidParams)?;
    }
    if let Some(raw) = args.exclude_hdr.as_deref() {
        filter.exclude_hdr_formats =
            parse_hdr_format_list(raw).map_err(ToolError::InvalidParams)?;
    }
    filter.free_only = args.free_only.unwrap_or(false);
    filter.exclude_hr = args.exclude_hr.unwrap_or(false);
    if let Some(min_seeders) = args.min_seeders {
        let min_seeders = u32::try_from(min_seeders).map_err(|_| {
            ToolError::InvalidParams("min_seeders must be between 0 and 4294967295".to_owned())
        })?;
        filter.min_seeders = Some(min_seeders);
    }
    filter.min_size_gb = args.min_size_gb;
    filter.max_size_gb = args.max_size_gb;
    if let Some(raw) = args.include.as_deref() {
        filter.include_keywords = parse_keyword_list(raw).map_err(ToolError::InvalidParams)?;
    }
    if let Some(raw) = args.exclude.as_deref() {
        filter.exclude_keywords = parse_keyword_list(raw).map_err(ToolError::InvalidParams)?;
    }
    let filter = filter
        .normalized()
        .map_err(|error| ToolError::InvalidParams(format!("{}: {}", error.field, error.message)))?;
    let sort_by = match args.sort_by.as_deref() {
        Some(raw) => SearchSortBy::parse(raw).ok_or_else(|| {
            ToolError::InvalidParams(
                "sort_by must be one of score, seeders, size, pubdate".to_owned(),
            )
        })?,
        None => SearchSortBy::Score,
    };
    let sort_order = match args.sort_order.as_deref() {
        Some(raw) => SortOrder::parse(raw)
            .ok_or_else(|| ToolError::InvalidParams("sort_order must be desc or asc".to_owned()))?,
        None => SortOrder::Desc,
    };
    let sort = SearchSort {
        sort_by,
        sort_order,
    };
    let outcome = match (args.media_source.as_deref(), args.media_id.as_deref()) {
        (Some(source), Some(id)) => {
            let source = validate_positive_text("media_source", source, 64)?;
            let id = validate_positive_text("media_id", id, 128)?;
            let query = MediaSearchQuery {
                media_id: id,
                media_source: source,
                media_type,
                area: None,
                season: args.season,
                site_ids: args.site_ids.clone(),
                site_page: page.saturating_sub(1),
                user_id: Some(user.id),
                include_candidates: true,
            };
            ctx.search
                .search_media(query)
                .await
                .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?
        }
        (None, None) => {
            let keyword = args.keyword.as_deref().unwrap_or("");
            let keyword = if keyword.trim().is_empty() {
                return Err(ToolError::InvalidParams(
                    "keyword or media_source + media_id is required".to_owned(),
                ));
            } else {
                validate_positive_text("keyword", keyword, 256)?
            };
            let query = SearchQuery {
                keyword,
                media_type,
                site_page: page.saturating_sub(1),
                site_ids: args.site_ids.clone(),
                user_id: Some(user.id),
                include_candidates: true,
            };
            ctx.search
                .search_title(query)
                .await
                .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?
        }
        _ => {
            return Err(ToolError::InvalidParams(
                "media_source and media_id must be provided together".to_owned(),
            ));
        }
    };
    // 二次筛选/重评分/重排只作用于本次响应视图，不修改搜索引擎缓存中的完整结果。
    let view = filter_and_sort(&outcome.results, profile.as_ref(), &filter, sort);
    let total_results = view.len();
    // 站点抓取页已经是 0-based 的 page-1，结果集就是该页内容；不能再按 page 二次偏移。
    let items: Vec<&omni_engine::SearchContext> = view.iter().take(page_size as usize).collect();
    serialize_sanitized(&json!({
        "search_id": outcome.search_id,
        "total_results": total_results,
        "page": page,
        "page_size": page_size,
        "items": items,
    }))
}

async fn list_downloads(ctx: &McpContext, user: &User, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        downloader_id: Option<i64>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        page_size: Option<u32>,
    }
    let args: Args = parse_args(args)?;
    let status = args
        .status
        .as_deref()
        .map(DownloadStatus::from_str)
        .transpose()
        .map_err(ToolError::InvalidParams)?;
    let query = LiveDownloadQuery {
        downloader_id: args.downloader_id,
        status,
        page: args.page.unwrap_or(1).max(1),
        page_size: args.page_size.unwrap_or(20).clamp(1, 50),
        retry_auth: false,
    };
    let result = ctx
        .downloads
        .list_live_downloads(user, &query)
        .await
        .map_err(|error| ToolError::Execution(truncate_text(&error.message(), 512)))?;
    serialize_sanitized(&result)
}

async fn submit_download(ctx: &McpContext, user: &User, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        enclosure: Option<String>,
        #[serde(default)]
        torrent_cache_hash: Option<String>,
        #[serde(default)]
        site_id: Option<i64>,
        #[serde(default)]
        downloader_id: Option<i64>,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        media_source: Option<String>,
        #[serde(default)]
        media_id: Option<String>,
        #[serde(default)]
        season: Option<i64>,
        #[serde(default)]
        episodes: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        save_path: Option<String>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        tags: Option<Vec<String>>,
        #[serde(default)]
        paused: bool,
        #[serde(default)]
        download_limit: Option<u64>,
        #[serde(default)]
        upload_limit: Option<u64>,
    }
    let args: Args = parse_args(args)?;
    let media_type = args
        .media_type
        .as_deref()
        .map(parse_media_type)
        .transpose()?;
    let enclosure = validate_optional_text("enclosure", args.enclosure.as_deref(), 8_192)?;
    let torrent_cache_hash = validate_optional_text(
        "torrent_cache_hash",
        args.torrent_cache_hash.as_deref(),
        128,
    )?;
    if enclosure.is_some() == torrent_cache_hash.is_some() {
        return Err(ToolError::InvalidParams(
            "exactly one of enclosure or torrent_cache_hash is required".to_owned(),
        ));
    }
    let site_id = validate_positive_id("site_id", args.site_id)?;
    let downloader_id = validate_positive_id("downloader_id", args.downloader_id)?;
    let media_source = match args
        .media_source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => None,
        Some(raw) if matches!(raw, "tmdb" | "douban") => Some(raw.to_owned()),
        Some(_) => {
            return Err(ToolError::InvalidParams(
                "media_source must be tmdb or douban".to_owned(),
            ));
        }
    };
    let media_id = validate_optional_text("media_id", args.media_id.as_deref(), 128)?;
    if media_source.is_some() != media_id.is_some() {
        return Err(ToolError::InvalidParams(
            "media_source and media_id must be provided together".to_owned(),
        ));
    }
    if let Some(season) = args.season {
        if !(0..=10_000).contains(&season) {
            return Err(ToolError::InvalidParams(
                "season must be in 0..=10000".to_owned(),
            ));
        }
    }
    let episodes = validate_optional_text("episodes", args.episodes.as_deref(), 256)?;
    let title = validate_optional_text("title", args.title.as_deref(), 2_048)?;
    let save_path = validate_optional_text("save_path", args.save_path.as_deref(), 1_024)?;
    let category = validate_optional_text("category", args.category.as_deref(), 128)?;
    let tags = validate_tags(args.tags)?;
    let download_limit = validate_limit("download_limit", args.download_limit)?;
    let upload_limit = validate_limit("upload_limit", args.upload_limit)?;
    let input = SubmitDownloadInput {
        enclosure,
        torrent_cache_hash,
        site_id,
        downloader_id,
        media_type,
        media_source,
        media_id,
        season: args.season,
        episodes,
        title,
        save_path,
        category,
        tags,
        paused: args.paused,
        ratio_limit: None,
        seeding_time_limit: None,
        download_limit,
        upload_limit,
    };
    let submission = ctx
        .downloads
        .submit_download(user, input)
        .await
        .map_err(|error| ToolError::Execution(truncate_text(&error.message(), 512)))?;
    serialize_sanitized(&submission)
}

async fn list_subscriptions(
    ctx: &McpContext,
    user: &User,
    args: &Value,
) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        page_size: Option<u32>,
    }
    let args: Args = parse_args(args)?;
    let status = args
        .status
        .as_deref()
        .map(SubscriptionStatus::from_str)
        .transpose()
        .map_err(ToolError::InvalidParams)?;
    let media_type = args
        .media_type
        .as_deref()
        .map(parse_media_type)
        .transpose()?;
    let page = args.page.unwrap_or(1).max(1);
    let page_size = args.page_size.unwrap_or(20).clamp(1, 50);
    let (items, total) = ctx
        .subscriptions
        .list(user, status, media_type, page, page_size)
        .await
        .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?;
    serialize_sanitized(&json!({
        "items": items,
        "total": total,
        "page": page,
        "page_size": page_size,
    }))
}

async fn create_subscription(
    ctx: &McpContext,
    user: &User,
    args: &Value,
) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        media_source: Option<String>,
        #[serde(default)]
        media_id: Option<String>,
        #[serde(default)]
        year: Option<i64>,
        #[serde(default)]
        season: Option<i64>,
        #[serde(default)]
        episode_offset: Option<i64>,
        #[serde(default)]
        total_episodes: Option<i64>,
        #[serde(default)]
        quality_filter: Option<String>,
        #[serde(default)]
        resolution_filter: Option<String>,
        #[serde(default)]
        site_ids: Vec<i64>,
        #[serde(default)]
        downloader_id: Option<i64>,
        #[serde(default)]
        save_path: Option<String>,
        #[serde(default)]
        priority_profile_id: Option<i64>,
        #[serde(default)]
        check_interval_secs: Option<i64>,
    }
    let args: Args = parse_args(args)?;
    if let Some(profile_id) = args.priority_profile_id {
        if profile_id <= 0 {
            return Err(ToolError::InvalidParams(
                "priority_profile_id must be a positive integer".to_owned(),
            ));
        }
        let exists = ctx
            .priority_profiles
            .get_by_id(profile_id)
            .await
            .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 256)))?
            .is_some();
        if !exists {
            return Err(ToolError::InvalidParams(
                "priority_profile_id does not exist".to_owned(),
            ));
        }
    }
    let title = validate_positive_text("title", args.title.as_deref().unwrap_or(""), 512)?;
    let media_source = validate_positive_text(
        "media_source",
        args.media_source.as_deref().unwrap_or(""),
        64,
    )?;
    let media_id = validate_positive_text("media_id", args.media_id.as_deref().unwrap_or(""), 128)?;
    let media_type = parse_media_type(args.media_type.as_deref().unwrap_or(""))?;
    if !matches!(media_type, MediaType::Movie | MediaType::Tv) {
        return Err(ToolError::InvalidParams(
            "media_type must be movie or tv".to_owned(),
        ));
    }
    if args.site_ids.len() > 64 {
        return Err(ToolError::InvalidParams(
            "site_ids cannot exceed 64".to_owned(),
        ));
    }
    let input = NewSubscription {
        user_id: user.id,
        title,
        media_type,
        media_source,
        media_id,
        year: args.year,
        season: args.season,
        episode_offset: args.episode_offset.unwrap_or(0),
        total_episodes: args.total_episodes,
        downloaded_episodes: Vec::new(),
        quality_filter: args.quality_filter,
        resolution_filter: args.resolution_filter,
        site_ids: args.site_ids,
        downloader_id: args.downloader_id,
        save_path: args.save_path,
        priority_profile_id: args.priority_profile_id,
        status: SubscriptionStatus::Active,
        check_interval_secs: args
            .check_interval_secs
            .unwrap_or(3_600)
            .clamp(300, 604_800),
        next_check_at: None,
    };
    let record = ctx
        .subscriptions
        .create(user, input)
        .await
        .map_err(|error| match &error {
            SubscribeError::InvalidInput { field, message } => {
                ToolError::InvalidParams(truncate_text(&format!("{field}: {message}"), 512))
            }
            SubscribeError::Storage(StorageError::InvalidData(detail)) => {
                ToolError::InvalidParams(truncate_text(detail, 512))
            }
            _ => ToolError::Execution(truncate_text(&error.to_string(), 512)),
        })?;
    serialize_sanitized(&record)
}

async fn list_transfers(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        page: Option<u32>,
        #[serde(default)]
        page_size: Option<u32>,
    }
    let args: Args = parse_args(args)?;
    let status = args
        .status
        .as_deref()
        .map(TransferStatus::from_str)
        .transpose()
        .map_err(ToolError::InvalidParams)?;
    let page = args.page.unwrap_or(1).max(1);
    let page_size = args.page_size.unwrap_or(20).clamp(1, 50);
    let (items, total) = ctx
        .transfers
        .list_page(None, status, page, page_size)
        .await
        .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?;
    serialize_sanitized(&json!({
        "items": items,
        "total": total,
        "page": page,
        "page_size": page_size,
    }))
}

async fn search_music(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        query: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    }
    let args: Args = parse_args(args)?;
    let query = validate_positive_text("query", &args.query, 256)?;
    let kind = args
        .kind
        .as_deref()
        .unwrap_or("recording")
        .parse::<MusicSearchKind>()
        .map_err(|error| ToolError::InvalidParams(error.to_string()))?;
    let limit = args.limit.unwrap_or(20).clamp(1, 50);
    let response = ctx
        .music
        .search_musicbrainz(&query, kind, limit)
        .await
        .map_err(|error| ToolError::Execution(truncate_text(&error.to_string(), 512)))?;
    serialize_sanitized(&response)
}

fn default_scrape_true() -> bool {
    true
}

fn default_scrape_limit() -> usize {
    omni_engine::DEFAULT_SCRAPE_LIMIT
}

fn validate_scrape_args(
    media_type: Option<MediaType>,
    tmdb_id: Option<i64>,
    limit: usize,
) -> Result<(), ToolError> {
    if let Some(media_type) = media_type {
        if !matches!(media_type, MediaType::Movie | MediaType::Tv) {
            return Err(ToolError::InvalidParams(
                "media_type 仅支持 movie 或 tv".to_owned(),
            ));
        }
    }
    if let Some(tmdb_id) = tmdb_id {
        if tmdb_id <= 0 {
            return Err(ToolError::InvalidParams("tmdb_id 必须为正整数".to_owned()));
        }
    }
    if limit == 0 || limit > omni_engine::MAX_SCRAPE_LIMIT {
        return Err(ToolError::InvalidParams(format!(
            "limit 必须在 1..={} 之间",
            omni_engine::MAX_SCRAPE_LIMIT
        )));
    }
    Ok(())
}

async fn scrape_path(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        path: String,
        #[serde(default)]
        media_type: Option<MediaType>,
        #[serde(default)]
        tmdb_id: Option<i64>,
        #[serde(default)]
        overwrite_nfo: bool,
        #[serde(default)]
        overwrite_artwork: bool,
        #[serde(default = "default_scrape_true")]
        download_artwork: bool,
        #[serde(default)]
        dry_run: bool,
        #[serde(default = "default_scrape_limit")]
        limit: usize,
        #[serde(default)]
        storage_mode: ScrapeStorageMode,
    }
    let args: Args = parse_args(args)?;
    validate_scrape_args(args.media_type, args.tmdb_id, args.limit)?;
    let options = ScrapeOptions {
        media_type: args.media_type,
        tmdb_id: args.tmdb_id,
        overwrite_nfo: args.overwrite_nfo,
        overwrite_artwork: args.overwrite_artwork,
        download_artwork: args.download_artwork,
        dry_run: args.dry_run,
        limit: args.limit,
        storage_mode: args.storage_mode,
    };
    let report = ctx
        .scrape
        .scrape_path(&args.path, options)
        .await
        .map_err(map_scrape_tool_error)?;
    serialize_scrape_report(&report, &report.target_path)
}

async fn scrape_library_root(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        root_id: i64,
        #[serde(default)]
        overwrite_nfo: bool,
        #[serde(default)]
        overwrite_artwork: bool,
        #[serde(default = "default_scrape_true")]
        download_artwork: bool,
        #[serde(default)]
        dry_run: bool,
        #[serde(default = "default_scrape_limit")]
        limit: usize,
        #[serde(default = "default_scrape_true")]
        rescan_after: bool,
        #[serde(default)]
        storage_mode: ScrapeStorageMode,
    }
    let args: Args = parse_args(args)?;
    if args.root_id <= 0 {
        return Err(ToolError::InvalidParams("root_id 必须为正整数".to_owned()));
    }
    validate_scrape_args(None, None, args.limit)?;
    let options = ScrapeOptions {
        media_type: None,
        tmdb_id: None,
        overwrite_nfo: args.overwrite_nfo,
        overwrite_artwork: args.overwrite_artwork,
        download_artwork: args.download_artwork,
        dry_run: args.dry_run,
        limit: args.limit,
        storage_mode: args.storage_mode,
    };
    let report = ctx
        .scrape
        .scrape_library_root(args.root_id, options, args.rescan_after)
        .await
        .map_err(map_scrape_tool_error)?;
    serialize_scrape_report(&report, &report.target_path)
}

async fn identify_library_item(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        item_id: i64,
        media_type: MediaType,
        tmdb_id: i64,
        #[serde(default)]
        season_number: Option<i64>,
        #[serde(default)]
        episode_number: Option<i64>,
        #[serde(default = "default_scrape_true")]
        download_artwork: bool,
        #[serde(default = "default_scrape_true")]
        lock: bool,
    }
    let args: Args = parse_args(args)?;
    if args.item_id <= 0 {
        return Err(ToolError::InvalidParams("item_id 必须为正整数".to_owned()));
    }
    validate_scrape_args(
        Some(args.media_type),
        Some(args.tmdb_id),
        omni_engine::DEFAULT_SCRAPE_LIMIT,
    )?;
    if args.season_number.is_some_and(|value| value < 0) {
        return Err(ToolError::InvalidParams(
            "season_number 必须为非负整数".to_owned(),
        ));
    }
    if args.episode_number.is_some_and(|value| value < 0) {
        return Err(ToolError::InvalidParams(
            "episode_number 必须为非负整数".to_owned(),
        ));
    }
    let updated = ctx
        .scrape
        .identify_item(
            args.item_id,
            IdentifyRequest {
                media_type: args.media_type,
                tmdb_id: args.tmdb_id,
                season_number: args.season_number,
                episode_number: args.episode_number,
                download_artwork: args.download_artwork,
                lock: args.lock,
            },
        )
        .await
        .map_err(map_scrape_tool_error)?;
    serialize_sanitized(&json!({
        "id": updated.id,
        "root_id": updated.root_id,
        "parent_id": updated.parent_id,
        "item_type": updated.item_type,
        "title": updated.title,
        "original_title": updated.original_title,
        "overview": updated.overview,
        "year": updated.year,
        "premiere_date": updated.premiere_date,
        "season_number": updated.season_number,
        "episode_number": updated.episode_number,
        "tmdb_id": updated.tmdb_id,
        "imdb_id": updated.imdb_id,
        "metadata_locked": updated.metadata_locked,
        "poster_path": updated.poster_path,
        "backdrop_path": updated.backdrop_path,
        "updated_at": updated.updated_at,
    }))
}

async fn delete_library_item(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        item_id: i64,
        mode: DeleteMode,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        confirm_entire_torrent: bool,
        #[serde(default)]
        force: bool,
    }
    let args: Args = parse_args(args)?;
    if args.item_id <= 0 {
        return Err(ToolError::InvalidParams("item_id 必须为正整数".to_owned()));
    }
    let response = ctx
        .library_safety
        .delete_item(
            args.item_id,
            &DeleteItemRequest {
                mode: args.mode,
                dry_run: args.dry_run,
                confirm_entire_torrent: args.confirm_entire_torrent,
                force: args.force,
            },
        )
        .await
        .map_err(map_safety_tool_error)?;
    serialize_sanitized(&response)
}

async fn inspect_library_orphans(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {}
    let _: Args = parse_args(args)?;
    let response = ctx
        .library_safety
        .inspect_orphans()
        .await
        .map_err(map_safety_tool_error)?;
    serialize_sanitized(&response)
}

async fn clean_library_orphans(ctx: &McpContext, args: &Value) -> Result<Value, ToolError> {
    let request: CleanOrphansRequest = parse_args(args)?;
    let response = ctx
        .library_safety
        .clean_orphans(&request)
        .await
        .map_err(map_safety_tool_error)?;
    serialize_sanitized(&response)
}

fn map_safety_tool_error(error: LibrarySafetyError) -> ToolError {
    match error {
        LibrarySafetyError::NotFound(message)
        | LibrarySafetyError::InvalidInput { message, .. }
        | LibrarySafetyError::Conflict { message, .. }
        | LibrarySafetyError::Unavailable { message, .. } => {
            ToolError::Execution(truncate_text(&message, 512))
        }
        LibrarySafetyError::Storage(_) | LibrarySafetyError::Internal(_) => {
            ToolError::Execution("媒体库安全操作失败".to_owned())
        }
    }
}

/// 执行内置工具；调用方已完成 Scope/超管权限校验。
pub(crate) async fn execute_tool(
    ctx: &McpContext,
    user: &User,
    name: &str,
    args: &Value,
) -> Result<Value, ToolError> {
    match name {
        "recognize_media" => recognize_media(ctx, args).await,
        "search_media" => search_media(ctx, args).await,
        "search_torrents" => search_torrents(ctx, user, args).await,
        "list_downloads" => list_downloads(ctx, user, args).await,
        "submit_download" => submit_download(ctx, user, args).await,
        "list_subscriptions" => list_subscriptions(ctx, user, args).await,
        "create_subscription" => create_subscription(ctx, user, args).await,
        "list_transfers" => list_transfers(ctx, args).await,
        "search_music" => search_music(ctx, args).await,
        "scrape_path" => scrape_path(ctx, args).await,
        "scrape_library_root" => scrape_library_root(ctx, args).await,
        "identify_library_item" => identify_library_item(ctx, args).await,
        "delete_library_item" => delete_library_item(ctx, args).await,
        "inspect_library_orphans" => inspect_library_orphans(ctx, args).await,
        "clean_library_orphans" => clean_library_orphans(ctx, args).await,
        other => Err(ToolError::InvalidParams(format!(
            "unknown tool: {}",
            truncate_text(other, 64)
        ))),
    }
}

/// 返回工具参数中用于审计的工具名（绝不包含参数值）。
pub(crate) fn tool_name_from_params(params: &Value) -> Option<String> {
    params
        .get("name")
        .and_then(Value::as_str)
        .map(|name| truncate_text(name, 64))
}

#[cfg(test)]
mod tests {
    use super::{validate_limit, validate_tags};

    #[test]
    fn mcp_limits_and_tags_reject_overflows_and_commas() {
        assert_eq!(
            validate_limit("download_limit", Some(1024)).expect("limit"),
            Some(1024)
        );
        assert_eq!(
            validate_limit("download_limit", Some(i32::MAX as u64 - 1)).expect("max limit"),
            Some(i32::MAX as u64 - 1)
        );
        assert!(validate_limit("download_limit", Some(i32::MAX as u64)).is_err());
        assert!(validate_tags(Some(vec!["a,b".to_owned()])).is_err());
        assert_eq!(
            validate_tags(Some(vec![" hd ".to_owned(), "hd".to_owned()])).expect("tags"),
            Some(vec!["hd".to_owned()])
        );
    }
}
