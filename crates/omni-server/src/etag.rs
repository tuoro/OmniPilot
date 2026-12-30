//! 共享的 RFC 9110 `If-None-Match` 严格解析与比较。
//!
//! 仅接受规范 `*`、`"..."` 或 `W/"..."` 实体标签列表；任意成员语法非法或
//! 头部总长度超过上限时整组头部不匹配，避免畸形头被逗号误拆后误命中 304。

use axum::http::{HeaderMap, header};

pub(crate) const IF_NONE_MATCH_MAX_BYTES: usize = 4096;

pub(crate) fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let mut total = 0_usize;
    for value in headers.get_all(header::IF_NONE_MATCH).iter() {
        total = total.saturating_add(value.len());
        if total > IF_NONE_MATCH_MAX_BYTES {
            return false;
        }
    }
    headers.get_all(header::IF_NONE_MATCH).iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|raw| if_none_match_value_matches(raw, etag))
    })
}

/// RFC 9110 引号感知的 `If-None-Match` 单个字段值解析：仅接受规范 `*`、`"..."` 或
/// `W/"..."` 列表；任意成员语法非法则整行不匹配，避免畸形头被逗号误拆后误命中 304。
fn if_none_match_value_matches(raw: &str, etag: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut position = 0_usize;
    skip_ows(bytes, &mut position);
    if position == bytes.len() {
        return false;
    }
    if bytes[position] == b'*' {
        position += 1;
        skip_ows(bytes, &mut position);
        return position == bytes.len();
    }
    let mut matched = false;
    loop {
        let Some((_weak, opaque)) = parse_entity_tag(bytes, &mut position) else {
            return false;
        };
        if opaque == etag.as_bytes() {
            matched = true;
        }
        skip_ows(bytes, &mut position);
        match bytes.get(position).copied() {
            None => return matched,
            Some(b',') => {
                position += 1;
                skip_ows(bytes, &mut position);
                if position == bytes.len() {
                    return false;
                }
            }
            Some(_) => return false,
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

    use super::{if_none_match_matches, if_none_match_value_matches};

    #[test]
    fn parser_handles_quoted_commas_and_weak_tags() {
        let etag = "\"a,b\"";
        assert!(if_none_match_value_matches(etag, etag));
        assert!(if_none_match_value_matches("W/\"a,b\"", etag));
        assert!(if_none_match_value_matches("\"x,y\", W/\"a,b\"", etag));
        assert!(if_none_match_value_matches("  \"x\" ,  \"a,b\"  ", etag));
        assert!(if_none_match_value_matches("*", etag));
        assert!(if_none_match_value_matches(" * ", etag));
        assert!(!if_none_match_value_matches("\"a\", \"b\"", etag));
        assert!(!if_none_match_value_matches("\"a,b\"x", etag));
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
            assert!(
                !if_none_match_value_matches(malformed, etag),
                "malformed header must not match: {malformed:?}"
            );
        }
        assert!(if_none_match_value_matches("W/\"abc\"", etag));
        assert!(if_none_match_value_matches("\"x\", W/\"abc\"", etag));

        let mut headers = HeaderMap::new();
        let oversized = format!("{etag}, {}", " ".repeat(4096));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&oversized).expect("header"),
        );
        assert!(!if_none_match_matches(&headers, etag));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"x\", W/{etag}")).expect("header"),
        );
        assert!(if_none_match_matches(&headers, etag));
    }
}
