//! 音乐库 API（`/api/v1/music/*`）：搜索/发行版/扫描/标签/整理。

use std::fmt::Write as _;

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use omni_music::{
    MusicError, MusicSearchKind, MusicTagPatch, OrganizeMode, OrganizeRequest,
    sanitize_audio_filename,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::api::validation::{
    EmptyQuery, body_rejection, field_error, path_rejection, query_rejection,
};
use crate::auth::{AuthUser, ResourceAuth, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicSearchQuery {
    #[serde(default, alias = "query")]
    q: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicScanRequest {
    path: String,
    #[serde(default)]
    max_files: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicTagRequest {
    path: String,
    #[serde(default)]
    tags: Option<MusicTagPatch>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    album_artist: Option<String>,
    #[serde(default)]
    track: Option<u32>,
    #[serde(default)]
    disc: Option<u32>,
    #[serde(default)]
    year: Option<u16>,
    #[serde(default)]
    genre: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicOrganizeRequest {
    source: String,
    target_dir: String,
    mode: OrganizeMode,
    #[serde(default)]
    filename: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicCoverQuery {
    path: String,
}

pub(crate) fn map_music_error(error: MusicError) -> ApiError {
    match error {
        MusicError::Busy => ApiError::rate_limited("音乐文件 I/O 繁忙，请稍后重试", Some(1)),
        MusicError::RateLimited(message) => ApiError::rate_limited(&message, Some(1)),
        MusicError::InvalidInput(message) => field_error("body", "input", message),
        MusicError::InvalidPath(message) => field_error("body", "path", message),
        MusicError::InvalidExtension => field_error("body", "path", "不支持的音频扩展名"),
        MusicError::NotFound(message) => ApiError::not_found(message),
        MusicError::Conflict(message) => ApiError::conflict("music_conflict", message),
        MusicError::Scrape(message) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "music_upstream_error", message)
        }
        MusicError::Io(message) | MusicError::Tag(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "music_error", message)
        }
    }
}

fn validate_path_text(location: &str, field: &str, raw: &str) -> Result<String, ApiError> {
    if raw.len() > 4096 {
        return Err(field_error(location, field, "路径长度不合法"));
    }
    if raw.chars().any(char::is_control) {
        return Err(field_error(location, field, "路径不能包含控制字符"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(field_error(location, field, "路径长度不合法"));
    }
    if trimmed.starts_with("\\\\")
        || trimmed.starts_with("//")
        || has_windows_unc_or_device_prefix(trimmed)
    {
        return Err(field_error(location, field, "路径不能是 UNC 或设备路径"));
    }
    Ok(trimmed.to_owned())
}

#[cfg(windows)]
fn has_windows_unc_or_device_prefix(path: &str) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        std::path::Path::new(path).components().next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
            )
    )
}

#[cfg(not(windows))]
const fn has_windows_unc_or_device_prefix(_path: &str) -> bool {
    false
}

fn is_cross_site_fetch(headers: &HeaderMap) -> bool {
    headers.get_all("sec-fetch-site").iter().any(|value| {
        value.to_str().is_ok_and(|raw| {
            raw.split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("cross-site"))
        })
    })
}

/// `GET /api/v1/music/search`（登录用户）。
pub(crate) async fn search_music(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<MusicSearchQuery>, QueryRejection>,
) -> Result<Json<omni_music::MusicSearchResponse>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let raw = query.q.as_deref().unwrap_or("");
    let kind = match query.kind.as_deref() {
        Some(raw) => raw
            .parse::<MusicSearchKind>()
            .map_err(|error| field_error("query", "kind", error.to_string()))?,
        None => MusicSearchKind::Recording,
    };
    let limit = query.limit.unwrap_or(20).clamp(1, 50);
    let response = state
        .music
        .search_musicbrainz(raw, kind, limit)
        .await
        .map_err(map_music_error)?;
    Ok(Json(response))
}

/// `GET /api/v1/music/releases/{mbid}`（登录用户）。
pub(crate) async fn get_release(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<omni_music::MusicRelease>, ApiError> {
    let Path(mbid) = path.map_err(|_| path_rejection())?;
    let release = state
        .music
        .musicbrainz_release(&mbid)
        .await
        .map_err(map_music_error)?;
    Ok(Json(release))
}

/// `GET /api/v1/music/cover?path=...`（超管；Bearer 或资源 Cookie）。
pub(crate) async fn music_cover(
    State(state): State<AppState>,
    auth: ResourceAuth,
    headers: HeaderMap,
    query: Result<Query<MusicCoverQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    if !auth.user.is_superuser {
        return Err(ApiError::forbidden("仅管理员可访问音乐库封面"));
    }
    if is_cross_site_fetch(&headers) {
        return Err(ApiError::forbidden("跨站请求禁止访问音乐库封面"));
    }
    let Query(query) = query.map_err(|_| query_rejection())?;
    let path = validate_path_text("query", "path", &query.path)?;
    let cover = state
        .music
        .read_cover(std::path::Path::new(&path))
        .await
        .map_err(map_cover_music_error)?;
    let etag = cover_etag(&cover.bytes);
    let builder = if if_none_match_matches(&headers, &etag) {
        Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "private, no-cache")
            .header(header::VARY, "Authorization, Cookie")
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", "default-src 'none'; sandbox")
            .body(Body::empty())
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, cover.mime)
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", "default-src 'none'; sandbox")
            .header(header::CACHE_CONTROL, "private, no-cache")
            .header(header::VARY, "Authorization, Cookie")
            .header(header::ETAG, etag)
            .body(Body::from(cover.bytes))
    };
    builder.map_err(|_| ApiError::internal("构建封面响应失败"))
}

fn map_cover_music_error(error: MusicError) -> ApiError {
    match error {
        MusicError::InvalidInput(message) => field_error("query", "path", message),
        MusicError::InvalidPath(message) => field_error("query", "path", message),
        MusicError::InvalidExtension => field_error("query", "path", "不支持的音频扩展名"),
        // 标签解析/IO 细节可能含底层解析器字符串，封面端点统一返回固定通用文案。
        MusicError::Tag(_) | MusicError::Io(_) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "music_error",
            "读取音频封面失败",
        ),
        other => map_music_error(other),
    }
}

fn cover_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut etag = String::with_capacity(34);
    etag.push('"');
    for byte in &digest[..16] {
        let _ = write!(etag, "{byte:02x}");
    }
    etag.push('"');
    etag
}

const IF_NONE_MATCH_MAX_BYTES: usize = 4096;

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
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

/// `POST /api/v1/music/scan`（超管）。
pub(crate) async fn scan_music(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<MusicScanRequest>, JsonRejection>,
) -> Result<Json<omni_music::ScanResult>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let path = validate_path_text("body", "path", &request.path)?;
    let max_files = request.max_files.unwrap_or(omni_music::MAX_SCAN_FILES);
    if max_files == 0 || max_files > omni_music::MAX_SCAN_FILES {
        return Err(field_error(
            "body",
            "max_files",
            format!("max_files 须在 1..={} 之间", omni_music::MAX_SCAN_FILES),
        ));
    }
    let result = state
        .music
        .scan(std::path::Path::new(&path), max_files)
        .await
        .map_err(map_music_error)?;
    Ok(Json(result))
}

/// `POST /api/v1/music/tag`（超管）。
pub(crate) async fn tag_music(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<MusicTagRequest>, JsonRejection>,
) -> Result<Json<omni_music::MusicTag>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let path = validate_path_text("body", "path", &request.path)?;
    let mut patch = request.tags.unwrap_or_default();
    if let Some(value) = request.title {
        patch.title = Some(value);
    }
    if let Some(value) = request.artist {
        patch.artist = Some(value);
    }
    if let Some(value) = request.album {
        patch.album = Some(value);
    }
    if let Some(value) = request.album_artist {
        patch.album_artist = Some(value);
    }
    if let Some(value) = request.track {
        patch.track = Some(value);
    }
    if let Some(value) = request.disc {
        patch.disc = Some(value);
    }
    if let Some(value) = request.year {
        patch.year = Some(value);
    }
    if let Some(value) = request.genre {
        patch.genre = Some(value);
    }
    let tag = state
        .music
        .write_tags(std::path::Path::new(&path), &patch)
        .await
        .map_err(map_music_error)?;
    Ok(Json(tag))
}

/// `POST /api/v1/music/organize`（超管）。
pub(crate) async fn organize_music(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<MusicOrganizeRequest>, JsonRejection>,
) -> Result<Json<omni_music::OrganizeResult>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let source = validate_path_text("body", "source", &request.source)?;
    let target_dir = validate_path_text("body", "target_dir", &request.target_dir)?;
    let source_path = std::path::Path::new(&source);
    let extension = source_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if let Some(filename) = request.filename.as_deref() {
        sanitize_audio_filename(filename, extension).map_err(map_music_error)?;
    }
    let request = OrganizeRequest {
        source: source_path.to_path_buf(),
        target_dir: std::path::PathBuf::from(target_dir),
        mode: request.mode,
        filename: request.filename,
    };
    let result = state
        .music
        .organize(&request)
        .await
        .map_err(map_music_error)?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use omni_music::MusicError;

    use super::{
        if_none_match_matches, if_none_match_value_matches, map_cover_music_error,
        validate_path_text,
    };

    #[tokio::test]
    async fn cover_error_mapping_hides_tag_and_io_details() {
        for error in [
            MusicError::Tag("secret-tag-detail".to_owned()),
            MusicError::Io("secret-io-detail".to_owned()),
        ] {
            let response = map_cover_music_error(error).into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read error body");
            let value: serde_json::Value = serde_json::from_slice(&bytes).expect("error json");
            assert_eq!(value["code"], "music_error");
            assert_eq!(value["message"], "读取音频封面失败");
            assert!(
                !String::from_utf8_lossy(&bytes).contains("secret-"),
                "underlying detail leaked: {value}"
            );
        }
    }

    #[test]
    fn validate_path_text_rejects_unc_and_device_paths() {
        for raw in [
            r"\\attacker\share\x.wav",
            "//attacker/share/x.wav",
            r"\\?\UNC\a\b\x.wav",
        ] {
            let error = validate_path_text("query", "path", raw)
                .expect_err("UNC/device path must be rejected");
            assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(error.code(), "validation_error");
        }
        assert_eq!(
            validate_path_text("query", "path", " /tmp/ok.wav ").expect("normal path"),
            "/tmp/ok.wav"
        );
    }

    #[test]
    fn if_none_match_parser_handles_quoted_commas_and_weak_tags() {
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
    fn if_none_match_parser_rejects_malformed_and_oversized_headers() {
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
