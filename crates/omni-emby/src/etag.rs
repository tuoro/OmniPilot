//! 共享的 RFC 9110 `If-None-Match` 严格解析与比较。
//!
//! 仅接受规范 `*`、`"..."` 或 `W/"..."` 实体标签列表；任意成员语法非法或
//! 头部总长度超过上限时整组头部不匹配，避免畸形头被逗号误拆后误命中 304。
//!
//! 本模块由 `omni-emby`、`omni-subsonic`、`omni-audiobookshelf` 与 `omni-server`
//! 共用，任何调用方都不得再各自实现宽松的逗号拆分解析。

use axum::http::{HeaderMap, header};

/// `If-None-Match` 全部字段值合计允许的最大字节数（4096）；超过即判定不匹配。
pub const IF_NONE_MATCH_MAX_BYTES: usize = 4096;

/// 判断请求头中的 `If-None-Match` 是否命中给定 ETag（支持 `*`、弱标签与列表）。
///
/// 任一字段值语法非法、非 UTF-8 或全部字段值合计超过 [`IF_NONE_MATCH_MAX_BYTES`]
/// 时返回 `false`（fail-closed，绝不误判 304）。
pub fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let mut total = 0_usize;
    let mut matched = false;
    let mut seen_any = false;
    for value in headers.get_all(header::IF_NONE_MATCH).iter() {
        seen_any = true;
        total = total.saturating_add(value.len());
        if total > IF_NONE_MATCH_MAX_BYTES {
            return false;
        }
        let Ok(raw) = value.to_str() else {
            return false;
        };
        let Some(line_matched) = parse_if_none_match_value(raw, etag) else {
            return false;
        };
        if line_matched {
            matched = true;
        }
    }
    seen_any && matched
}

/// RFC 9110 引号感知的 `If-None-Match` 单个字段值解析：
/// 返回 `None` 表示语法非法（整个头部集合直接判不匹配），`Some(bool)` 表示语法合法且是否命中。
fn parse_if_none_match_value(raw: &str, etag: &str) -> Option<bool> {
    let bytes = raw.as_bytes();
    let mut position = 0_usize;
    skip_ows(bytes, &mut position);
    if position == bytes.len() {
        return None;
    }
    if bytes[position] == b'*' {
        position += 1;
        skip_ows(bytes, &mut position);
        return if position == bytes.len() {
            Some(true)
        } else {
            None
        };
    }
    let mut matched = false;
    loop {
        let (_weak, opaque) = parse_entity_tag(bytes, &mut position)?;
        if opaque == etag.as_bytes() {
            matched = true;
        }
        skip_ows(bytes, &mut position);
        match bytes.get(position).copied() {
            None => return Some(matched),
            Some(b',') => {
                position += 1;
                skip_ows(bytes, &mut position);
                if position == bytes.len() {
                    return None;
                }
            }
            Some(_) => return None,
        }
    }
}

fn skip_ows(bytes: &[u8], position: &mut usize) {
    while matches!(bytes.get(*position).copied(), Some(b' ' | b'\t')) {
        *position += 1;
    }
}

fn parse_entity_tag<'a>(bytes: &'a [u8], position: &mut usize) -> Option<(bool, &'a [u8])> {
    let mut cursor = *position;
    let weak = bytes
        .get(cursor..)
        .is_some_and(|rest| rest.starts_with(b"W/"));
    if weak {
        cursor += 2;
    }
    if bytes.get(cursor) != Some(&b'"') {
        return None;
    }
    let start = cursor;
    cursor += 1;
    loop {
        let byte = *bytes.get(cursor)?;
        if byte == b'"' {
            cursor += 1;
            *position = cursor;
            return Some((weak, &bytes[start..cursor]));
        }
        if !is_etagc(byte) {
            return None;
        }
        cursor += 1;
    }
}

fn is_etagc(byte: u8) -> bool {
    byte == 0x21 || (0x23..=0x7E).contains(&byte) || byte >= 0x80
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    use super::{if_none_match_matches, parse_if_none_match_value};

    #[test]
    fn parser_handles_quoted_commas_and_weak_tags() {
        let etag = "\"a,b\"";
        assert_eq!(parse_if_none_match_value(etag, etag), Some(true));
        assert_eq!(parse_if_none_match_value("W/\"a,b\"", etag), Some(true));
        assert_eq!(
            parse_if_none_match_value("\"x,y\", W/\"a,b\"", etag),
            Some(true)
        );
        assert_eq!(
            parse_if_none_match_value("  \"x\" ,  \"a,b\"  ", etag),
            Some(true)
        );
        assert_eq!(parse_if_none_match_value("*", etag), Some(true));
        assert_eq!(parse_if_none_match_value(" * ", etag), Some(true));
        assert_eq!(parse_if_none_match_value("\"a\", \"b\"", etag), Some(false));
        assert_eq!(parse_if_none_match_value("\"a,b\"x", etag), None);
    }

    #[test]
    fn parser_rejects_malformed_and_oversized_headers() {
        let etag = "\"abc\"";
        for malformed in [
            "",
            " ",
            ",",
            "\"abc\",",
            ",\"abc\"",
            "\"abc\",,",
            "\"abc\" garbage",
            "garbage,\"abc\"",
            "W/abc",
            "w/\"abc\"",
            "W/ \"abc\"",
            "\"abc\" \"def\"",
            "*,\"abc\"",
            "\"abc",
            "\"a\"b\"",
            "\"abc\"x",
            "\"a b\"",
            "\"abc\", \"def\" trailing",
        ] {
            assert_eq!(
                parse_if_none_match_value(malformed, etag),
                None,
                "malformed header must be rejected: {malformed:?}"
            );
        }
        assert_eq!(parse_if_none_match_value("W/\"abc\"", etag), Some(true));
        assert_eq!(
            parse_if_none_match_value("\"x\", W/\"abc\"", etag),
            Some(true)
        );

        let mut headers = HeaderMap::new();
        let oversized = format!("{etag}, {}", " ".repeat(4096));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&oversized).expect("header"),
        );
        assert!(!if_none_match_matches(&headers, etag));

        // 任一行畸形时整组头部不匹配，即使另一行匹配
        let mut mixed = HeaderMap::new();
        mixed.append(header::IF_NONE_MATCH, HeaderValue::from_static("garbage"));
        mixed.append(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(etag).expect("header"),
        );
        assert!(!if_none_match_matches(&mixed, etag));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"x\", W/{etag}")).expect("header"),
        );
        assert!(if_none_match_matches(&headers, etag));
    }
}
