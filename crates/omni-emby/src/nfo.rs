//! 有界纯 Rust `.nfo` 解析：不引入正则或 XML 依赖，按输入长度线性扫描。
//!
//! 仅识别 Emby 展示所需的一组标签；所有值都做空白裁剪、XML 实体解码与 CDATA
//! 解包，长度受 [`MAX_NFO_VALUE_CHARS`] 限制，避免恶意 NFO 造成内存放大。

use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::Path;

use crate::EmbyError;

/// `.nfo` 最大读取字节数（256 KiB）。
pub const MAX_NFO_BYTES: usize = 256 * 1024;

/// 单个元数据值最多保留的字符数。
const MAX_NFO_VALUE_CHARS: usize = 4_096;

/// `.nfo` 根元素类型（`<movie>` / `<episodedetails>`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NfoKind {
    /// 电影 NFO。
    Movie,
    /// 剧集单集 NFO。
    Episode,
}

/// 从 `.nfo` 提取的元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NfoMetadata {
    /// 根元素类型（未识别时为 `None`）。
    pub kind: Option<NfoKind>,
    /// 标题。
    pub title: Option<String>,
    /// 原始标题。
    pub original_title: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 简介。
    pub plot: Option<String>,
    /// TMDB ID。
    pub tmdb_id: Option<String>,
    /// IMDb ID。
    pub imdb_id: Option<String>,
    /// 季号。
    pub season: Option<i64>,
    /// 集号。
    pub episode: Option<i64>,
    /// 首映日期。
    pub premiered: Option<String>,
}

/// 需要从 `.nfo` 中提取的字段。
#[derive(Debug, Clone, Copy)]
enum Field {
    Title,
    OriginalTitle,
    Year,
    Plot,
    TmdbId,
    ImdbId,
    Season,
    Episode,
    Premiered,
}

/// 识别首个非声明/非注释元素的根标签名。
///
/// 注释、CDATA、处理指令、声明与游离的结束标签统一交给 [`skip_markup`] 整体跳过，
/// 注释/CDATA/PI 文本里出现的 `<movie>` / `<episodedetails>` 不会误导根类型。
fn detect_root_kind(text: &str) -> Option<NfoKind> {
    let mut cursor = 0usize;
    while let Some(offset) = text[cursor..].find('<') {
        let start = cursor + offset;
        if let Some(next) = skip_markup(text, start) {
            cursor = next;
            continue;
        }
        let rest = &text[start + 1..];
        let name_end = rest
            .find(|character: char| {
                character.is_whitespace() || character == '>' || character == '/'
            })
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        return if name.eq_ignore_ascii_case("movie") {
            Some(NfoKind::Movie)
        } else if name.eq_ignore_ascii_case("episodedetails") {
            Some(NfoKind::Episode)
        } else {
            None
        };
    }
    None
}

/// 解析 `.nfo` 字节（不 panic、容忍非法 UTF-8）。
#[must_use]
pub fn parse_nfo_bytes(bytes: &[u8]) -> NfoMetadata {
    let lossy = String::from_utf8_lossy(bytes);
    let text = lossy.strip_prefix('\u{feff}').unwrap_or(lossy.as_ref());
    let mut metadata = NfoMetadata {
        kind: detect_root_kind(text),
        ..NfoMetadata::default()
    };
    let mut cursor = 0usize;
    while let Some(offset) = text[cursor..].find('<') {
        let start = cursor + offset;
        if let Some(next) = skip_markup(text, start) {
            cursor = next;
            continue;
        }
        let Some(tag) = parse_open_tag(text, start) else {
            cursor = skip_invalid_markup(text, start);
            continue;
        };
        let field = classify_tag(tag.name, tag.attributes);
        let Some(field) = field else {
            cursor = tag.end;
            continue;
        };
        if tag.self_closing {
            cursor = tag.end;
            continue;
        }
        let Some((inner_end, close_end)) = find_element_close(text, tag.end, tag.name) else {
            break;
        };
        let value = extract_text(&text[tag.end..inner_end]);
        assign(&mut metadata, field, &value);
        cursor = close_end;
    }
    metadata
}

/// 有界读取并解析本地 `.nfo` 文件。
pub fn read_nfo_file(path: &Path) -> Result<NfoMetadata, EmbyError> {
    let file = open_nfo_file(path)?;
    read_nfo_from_file(file)
}

fn read_nfo_from_file(file: std::fs::File) -> Result<NfoMetadata, EmbyError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(EmbyError::BadRequest);
    }
    let max_bytes = MAX_NFO_BYTES as u64;
    if metadata.len() > max_bytes {
        return Err(EmbyError::BadRequest);
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_NFO_BYTES {
        return Err(EmbyError::BadRequest);
    }
    Ok(parse_nfo_bytes(&bytes))
}

/// 读取根目录内的 `.nfo` 文件：通过 fd-relative `openat(O_NOFOLLOW)` 打开根目录内
/// 普通文件（根目录自身为 symlink 也会被拒绝），并复用同一句柄读取，无 TOCTOU。
pub fn read_nfo_file_contained(root: &Path, path: &Path) -> Result<NfoMetadata, EmbyError> {
    let file = crate::stream::open_contained_handle(root, path)?;
    read_nfo_from_file(file)
}

#[cfg(unix)]
fn open_nfo_file(path: &Path) -> Result<std::fs::File, EmbyError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    Ok(options.open(path)?)
}

#[cfg(windows)]
fn open_nfo_file(path: &Path) -> Result<std::fs::File, EmbyError> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let link_metadata = std::fs::symlink_metadata(path)?;
    if link_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !link_metadata.is_file()
    {
        return Err(EmbyError::BadRequest);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err(EmbyError::BadRequest);
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_nfo_file(path: &Path) -> Result<std::fs::File, EmbyError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(EmbyError::BadRequest);
    }
    Ok(OpenOptions::new().read(true).open(path)?)
}

/// 跳过注释、CDATA、处理指令、声明与游离的结束标签；返回新的扫描位置。
fn skip_markup(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    if let Some(body) = rest.strip_prefix("<!--") {
        return Some(match body.find("-->") {
            Some(offset) => start + 4 + offset + 3,
            None => text.len(),
        });
    }
    if let Some(body) = rest.strip_prefix("<![CDATA[") {
        return Some(match body.find("]]>") {
            Some(offset) => start + 9 + offset + 3,
            None => text.len(),
        });
    }
    if let Some(body) = rest.strip_prefix("<?") {
        return Some(match body.find("?>") {
            Some(offset) => start + 2 + offset + 2,
            None => text.len(),
        });
    }
    if let Some(body) = rest.strip_prefix("<!") {
        return Some(match body.find('>') {
            Some(offset) => start + 2 + offset + 1,
            None => text.len(),
        });
    }
    if let Some(body) = rest.strip_prefix("</") {
        return Some(match body.find('>') {
            Some(offset) => start + offset + 3,
            None => text.len(),
        });
    }
    None
}

/// 跳过非法 `<` 到下一个 `<` 或 `>`（严格推进，保证外层扫描 O(n) 单趟）。
fn skip_invalid_markup(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut cursor = start.saturating_add(1);
    while cursor < bytes.len() && bytes[cursor] != b'<' && bytes[cursor] != b'>' {
        cursor += 1;
    }
    if cursor < bytes.len() && bytes[cursor] == b'>' {
        cursor + 1
    } else {
        cursor
    }
}

/// 解析后的开始标签（仅借用原文本）。
struct OpenTag<'a> {
    /// 原始标签名（大小写保持）。
    name: &'a str,
    /// 标签名与 `>` 之间的属性文本。
    attributes: &'a str,
    /// 标签结束 `>` 之后的位置。
    end: usize,
    /// 是否自闭合（`<tag/>`）。
    self_closing: bool,
}

/// 标签名最大字节数（防止超长畸形标签拖慢扫描）。
const MAX_TAG_NAME_BYTES: usize = 64;

/// 标签名只接受 ASCII 字母/数字与 `_`/`-`/`:`；任何非 ASCII 字节都立即终止扫描，
/// 从而保证扫描游标永远落在 UTF-8 字符边界上（切片绝不 panic）。
fn is_tag_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':')
}

fn parse_open_tag(text: &str, start: usize) -> Option<OpenTag<'_>> {
    let bytes = text.as_bytes();
    let name_start = start + 1;
    let mut cursor = name_start;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if !is_tag_name_byte(byte) {
            break;
        }
        if cursor - name_start >= MAX_TAG_NAME_BYTES {
            return None;
        }
        cursor += 1;
    }
    if cursor == name_start {
        return None;
    }
    let name = &text[name_start..cursor];
    let attributes_start = cursor;
    let mut quote: Option<u8> = None;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
        } else if byte == b'"' || byte == b'\'' {
            quote = Some(byte);
        } else if byte == b'>' {
            let mut attributes_end = cursor;
            let mut self_closing = false;
            if cursor > attributes_start && bytes[cursor - 1] == b'/' {
                self_closing = true;
                attributes_end = cursor - 1;
            }
            return Some(OpenTag {
                name,
                attributes: &text[attributes_start..attributes_end],
                end: cursor + 1,
                self_closing,
            });
        } else if byte == b'<' {
            return None;
        }
        cursor += 1;
    }
    None
}

fn classify_tag(name: &str, attributes: &str) -> Option<Field> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "title" => Some(Field::Title),
        "originaltitle" => Some(Field::OriginalTitle),
        "year" => Some(Field::Year),
        "plot" => Some(Field::Plot),
        "tmdbid" => Some(Field::TmdbId),
        "imdbid" => Some(Field::ImdbId),
        "season" => Some(Field::Season),
        "episode" => Some(Field::Episode),
        "premiered" => Some(Field::Premiered),
        "uniqueid" => match attribute_value(attributes, "type") {
            Some(kind) if kind.eq_ignore_ascii_case("tmdb") => Some(Field::TmdbId),
            Some(kind) if kind.eq_ignore_ascii_case("imdb") => Some(Field::ImdbId),
            _ => None,
        },
        _ => None,
    }
}

/// 找到与 `name` 匹配的结束标签，返回 `(结束标签起点, 结束标签之后)`。
fn find_element_close(text: &str, from: usize, name: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut index = from;
    while index < bytes.len() {
        let offset = text[index..].find('<')?;
        let start = index + offset;
        let rest = &text[start..];
        if let Some(body) = rest.strip_prefix("<!--") {
            let inner = body.find("-->")?;
            index = start + 4 + inner + 3;
            continue;
        }
        if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let inner = body.find("]]>")?;
            index = start + 9 + inner + 3;
            continue;
        }
        if let Some(body) = rest.strip_prefix("<?") {
            let inner = body.find("?>")?;
            index = start + 2 + inner + 2;
            continue;
        }
        if let Some(body) = rest.strip_prefix("<!") {
            let inner = body.find('>')?;
            index = start + 2 + inner + 1;
            continue;
        }
        let mut cursor = start + 1;
        let closing = bytes.get(cursor) == Some(&b'/');
        if closing {
            cursor += 1;
        }
        let name_start = cursor;
        // 仅接受 ASCII 标签名字节；遇到非 ASCII 字节（或任何分隔符）立即停止，
        // `cursor` 因此始终位于 UTF-8 字符边界，后续 `&text[..]` 切片不可能 panic。
        while cursor < bytes.len() && cursor - name_start < MAX_TAG_NAME_BYTES {
            let byte = bytes[cursor];
            if !is_tag_name_byte(byte) {
                break;
            }
            cursor += 1;
        }
        let tag_name = &text[name_start..cursor];
        let gt = cursor + text[cursor..].find('>')?;
        let self_closing = gt > start && bytes[gt - 1] == b'/';
        if tag_name.eq_ignore_ascii_case(name) {
            if closing {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((start, gt + 1));
                }
            } else if !self_closing {
                depth += 1;
            }
        }
        index = gt + 1;
    }
    None
}

/// 读取 `attributes` 中名为 `wanted` 的属性值（大小写不敏感）。
fn attribute_value(attributes: &str, wanted: &str) -> Option<String> {
    let bytes = attributes.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let key_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
            && bytes[index] != b'/'
        {
            index += 1;
        }
        let key = &attributes[key_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let quote = bytes[index];
        let value_start;
        if quote == b'"' || quote == b'\'' {
            index += 1;
            value_start = index;
            while index < bytes.len() && bytes[index] != quote {
                index += 1;
            }
        } else {
            value_start = index;
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'/'
            {
                index += 1;
            }
        }
        let value = &attributes[value_start..index];
        if index < bytes.len() && bytes[index] == quote {
            index += 1;
        }
        if key.eq_ignore_ascii_case(wanted) {
            return Some(
                decode_entities(value, MAX_NFO_VALUE_CHARS)
                    .trim()
                    .to_owned(),
            );
        }
    }
    None
}

/// 提取标签内部文本：去除嵌套标签/注释，解包 CDATA，解码实体并裁剪首尾空白。
fn extract_text(inner: &str) -> String {
    let mut output = String::new();
    let mut count = 0usize;
    let mut index = 0usize;
    while index < inner.len() && count < MAX_NFO_VALUE_CHARS {
        let rest = &inner[index..];
        if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let end = body.find("]]>").unwrap_or(body.len());
            push_str_limited(&mut output, &body[..end], &mut count);
            index += 9 + end + usize::from(end < body.len()) * 3;
            continue;
        }
        if let Some(body) = rest.strip_prefix("<!--") {
            index += match body.find("-->") {
                Some(offset) => 4 + offset + 3,
                None => rest.len(),
            };
            continue;
        }
        if let Some(body) = rest.strip_prefix('<') {
            index += match body.find('>') {
                Some(offset) => offset + 2,
                None => rest.len(),
            };
            continue;
        }
        if let Some((decoded, consumed)) = decode_entity(rest) {
            push_char_limited(&mut output, decoded, &mut count);
            index += consumed;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        push_char_limited(&mut output, ch, &mut count);
        index += ch.len_utf8();
    }
    output.trim().to_owned()
}

/// 解码纯文本中的 XML 实体（不处理标签）。
fn decode_entities(input: &str, limit: usize) -> String {
    let mut output = String::new();
    let mut count = 0usize;
    let mut index = 0usize;
    while index < input.len() && count < limit {
        let rest = &input[index..];
        if let Some((decoded, consumed)) = decode_entity(rest) {
            push_char_limited(&mut output, decoded, &mut count);
            index += consumed;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        push_char_limited(&mut output, ch, &mut count);
        index += ch.len_utf8();
    }
    output
}

/// 解码一个以 `&` 开头的实体，返回 `(字符, 消耗字节数)`。
fn decode_entity(input: &str) -> Option<(char, usize)> {
    if !input.starts_with('&') {
        return None;
    }
    let mut semicolon = None;
    for (offset, ch) in input.char_indices().take(16) {
        if ch == ';' {
            semicolon = Some(offset);
            break;
        }
    }
    let end = semicolon?;
    let entity = &input[1..end];
    let decoded = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            char::from_u32(u32::from_str_radix(&entity[2..], 16).ok()?)?
        }
        _ if entity.starts_with('#') => char::from_u32(entity[1..].parse::<u32>().ok()?)?,
        _ => return None,
    };
    Some((decoded, end + 1))
}

fn push_char_limited(output: &mut String, ch: char, count: &mut usize) {
    if *count >= MAX_NFO_VALUE_CHARS {
        return;
    }
    output.push(ch);
    *count += 1;
}

fn push_str_limited(output: &mut String, text: &str, count: &mut usize) {
    for ch in text.chars() {
        if *count >= MAX_NFO_VALUE_CHARS {
            break;
        }
        output.push(ch);
        *count += 1;
    }
}

fn assign(metadata: &mut NfoMetadata, field: Field, value: &str) {
    if value.is_empty() {
        return;
    }
    match field {
        Field::Title => set_once(&mut metadata.title, value),
        Field::OriginalTitle => set_once(&mut metadata.original_title, value),
        Field::Plot => set_once(&mut metadata.plot, value),
        Field::TmdbId => set_once(&mut metadata.tmdb_id, value),
        Field::ImdbId => set_once(&mut metadata.imdb_id, value),
        Field::Premiered => set_once(&mut metadata.premiered, value),
        Field::Year => {
            if metadata.year.is_none() {
                metadata.year = value.parse::<i64>().ok();
            }
        }
        Field::Season => {
            if metadata.season.is_none() {
                metadata.season = value
                    .parse::<i64>()
                    .ok()
                    .filter(|number| (0..=9999).contains(number));
            }
        }
        Field::Episode => {
            if metadata.episode.is_none() {
                metadata.episode = value
                    .parse::<i64>()
                    .ok()
                    .filter(|number| (0..=9999).contains(number));
            }
        }
    }
}

fn set_once(slot: &mut Option<String>, value: &str) {
    if slot.is_none() {
        *slot = Some(value.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omni-emby-nfo-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir is created");
        dir
    }

    #[test]
    fn parses_full_movie_nfo() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<movie>
  <title>The Matrix</title>
  <originaltitle>The Matrix Original</originaltitle>
  <year>1999</year>
  <plot>Neo learns the truth.</plot>
  <tmdbid>603</tmdbid>
  <imdbid>tt0133093</imdbid>
  <premiered>1999-03-31</premiered>
</movie>"#;
        let metadata = parse_nfo_bytes(xml.as_bytes());
        assert_eq!(metadata.title.as_deref(), Some("The Matrix"));
        assert_eq!(
            metadata.original_title.as_deref(),
            Some("The Matrix Original")
        );
        assert_eq!(metadata.year, Some(1999));
        assert_eq!(metadata.plot.as_deref(), Some("Neo learns the truth."));
        assert_eq!(metadata.tmdb_id.as_deref(), Some("603"));
        assert_eq!(metadata.imdb_id.as_deref(), Some("tt0133093"));
        assert_eq!(metadata.premiered.as_deref(), Some("1999-03-31"));
        assert_eq!(metadata.season, None);
        assert_eq!(metadata.episode, None);
    }

    #[test]
    fn parses_episode_nfo_and_unique_ids() {
        let xml = r#"<episodedetails>
  <title>Pilot</title>
  <season>1</season>
  <episode>2</episode>
  <uniqueid type="tmdb" default="true">1399</uniqueid>
  <uniqueid type='imdb'>tt0944947</uniqueid>
  <uniqueid type="tvdb">12345</uniqueid>
</episodedetails>"#;
        let metadata = parse_nfo_bytes(xml.as_bytes());
        assert_eq!(metadata.title.as_deref(), Some("Pilot"));
        assert_eq!(metadata.season, Some(1));
        assert_eq!(metadata.episode, Some(2));
        assert_eq!(metadata.tmdb_id.as_deref(), Some("1399"));
        assert_eq!(metadata.imdb_id.as_deref(), Some("tt0944947"));
    }

    #[test]
    fn root_kind_skips_comments_cdata_pi_and_declarations() {
        // P2-7：注释内的 `<episodedetails>` 不得误导 `<movie>` 根。
        let metadata =
            parse_nfo_bytes(b"<!-- <episodedetails> --><movie><title>Film</title></movie>");
        assert_eq!(metadata.kind, Some(NfoKind::Movie));
        assert_eq!(metadata.title.as_deref(), Some("Film"));

        let metadata = parse_nfo_bytes(
            b"<!-- <movie> --><episodedetails><title>Pilot</title></episodedetails>",
        );
        assert_eq!(metadata.kind, Some(NfoKind::Episode));
        assert_eq!(metadata.title.as_deref(), Some("Pilot"));

        // 多段注释/换行与嵌套的 `<!--` 文本同样整体跳过。
        let metadata = parse_nfo_bytes(
            b"<!-- note\n<movie>\n<episodedetails>\n--><!-- second <movie> -->\n<episodedetails><title>Pilot</title></episodedetails>",
        );
        assert_eq!(metadata.kind, Some(NfoKind::Episode));

        // CDATA 内的标签文本不参与根元素判断。
        let metadata = parse_nfo_bytes(
            b"<![CDATA[<episodedetails>]]><movie><title>CDATA Film</title></movie>",
        );
        assert_eq!(metadata.kind, Some(NfoKind::Movie));
        assert_eq!(metadata.title.as_deref(), Some("CDATA Film"));

        let metadata = parse_nfo_bytes(
            b"<![CDATA[<movie>]]><episodedetails><title>CDATA Pilot</title></episodedetails>",
        );
        assert_eq!(metadata.kind, Some(NfoKind::Episode));
        assert_eq!(metadata.title.as_deref(), Some("CDATA Pilot"));

        // XML 声明、处理指令与 DOCTYPE 声明内的标签文本同样跳过。
        let metadata = parse_nfo_bytes(
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<?xml-stylesheet href=\"<episodedetails>\"?>\n<!DOCTYPE episodedetails>\n<movie><title>PI Film</title></movie>",
        );
        assert_eq!(metadata.kind, Some(NfoKind::Movie));
        assert_eq!(metadata.title.as_deref(), Some("PI Film"));

        // 未闭合的注释/CDATA/PI 吞掉其后所有文本：根类型未知，绝不在其中匹配标签。
        assert_eq!(parse_nfo_bytes(b"<!-- <movie>").kind, None);
        assert_eq!(parse_nfo_bytes(b"<![CDATA[<movie>").kind, None);
        assert_eq!(parse_nfo_bytes(b"<?xml <movie>").kind, None);

        // 注释之后的首个真实根元素仍然生效。
        let metadata =
            parse_nfo_bytes(b"<!-- <movie> --><episodedetails><season>1</season></episodedetails>");
        assert_eq!(metadata.kind, Some(NfoKind::Episode));
        assert_eq!(metadata.season, Some(1));
    }

    #[test]
    fn decodes_entities_cdata_and_nested_tags() {
        let xml = "<movie><title>Fish &amp; Chips &lt;1999&gt; &quot;Q&quot; &apos;x&apos;</title>\
                   <plot><![CDATA[Line <b>one</b> & raw]]></plot>\
                   <originaltitle>A&#66;&#x43;</originaltitle>\
                   <premiered>1999&#45;03&#x2D;31</premiered>\
                   <tmdbid>1<b>2</b>3</tmdbid>\
                   <imdbid><![CDATA[tt0000001]]></imdbid></movie>";
        let metadata = parse_nfo_bytes(xml.as_bytes());
        assert_eq!(
            metadata.title.as_deref(),
            Some("Fish & Chips <1999> \"Q\" 'x'")
        );
        assert_eq!(metadata.plot.as_deref(), Some("Line <b>one</b> & raw"));
        assert_eq!(metadata.original_title.as_deref(), Some("ABC"));
        assert_eq!(metadata.premiered.as_deref(), Some("1999-03-31"));
        assert_eq!(metadata.tmdb_id.as_deref(), Some("123"));
        assert_eq!(metadata.imdb_id.as_deref(), Some("tt0000001"));
    }

    #[test]
    fn malformed_attributes_cdata_and_entity_boundaries_are_multibyte_safe() {
        // 1) 畸形属性（未闭合引号、非 ASCII 属性名、含 emoji 的属性值）不得吞掉后续
        //    合法标签，也不得在非字符边界切片导致 panic。
        let malformed = "\u{feff}<movie><uniqueid type=\"tmdb broken>42</uniqueid>\
            <uniqueid 中文=\"值\" type=\"imdb\">tt123</uniqueid>\
            <uniqueid type=\"tmdb\" extra=\"🎬\">77</uniqueid>\
            <title>标题 🎬 &amp; 副标题</title>\
            </movie>";
        let metadata = parse_nfo_bytes(malformed.as_bytes());
        assert_eq!(metadata.title.as_deref(), Some("标题 🎬 & 副标题"));
        assert_eq!(metadata.imdb_id.as_deref(), Some("tt123"));
        assert_eq!(metadata.tmdb_id.as_deref(), Some("77"));

        // 2) CDATA 与实体边界紧邻多字节 UTF-8 字符：CDATA 原样保留、实体正确解码、
        //    标签外文本继续拼接。
        let cdata = "<movie><plot><![CDATA[🎬 前<b>粗体</b> & raw 后]]>尾巴</plot>\
            <title>前&#x4E2D;后&#25991;尾 &amp; 结束</title>\
            <originaltitle>&#x1F600;🎬&lt;边界&gt;&#20320;</originaltitle>\
            <imdbid>tt&#49;&#50;3</imdbid></movie>";
        let metadata = parse_nfo_bytes(cdata.as_bytes());
        assert_eq!(
            metadata.plot.as_deref(),
            Some("🎬 前<b>粗体</b> & raw 后尾巴")
        );
        assert_eq!(metadata.title.as_deref(), Some("前中后文尾 & 结束"));
        assert_eq!(metadata.original_title.as_deref(), Some("😀🎬<边界>你"));
        assert_eq!(metadata.imdb_id.as_deref(), Some("tt123"));

        // 3) 非法/超界实体保持字面量且不 panic（`&amp` 缺分号、非法十六进制、空数字实体）。
        let invalid_entity = "<movie><title>A&amp🎬B&amp;C&#xZZ;D&#;E&amp</title></movie>";
        let metadata = parse_nfo_bytes(invalid_entity.as_bytes());
        assert_eq!(metadata.title.as_deref(), Some("A&amp🎬B&C&#xZZ;D&#;E&amp"));

        // 4) 截断在 CDATA/注释/多字节字符中间的输入同样安全。
        for truncated in [
            "<movie><plot><![CDATA[🎬 未闭合",
            "<movie><title>中文 &amp; 未闭合",
            "<movie><!-- 注释 🎬",
            "<movie><uniqueid type=\"tmdb\" extra=\"🎬",
        ] {
            let _ = parse_nfo_bytes(truncated.as_bytes());
        }
    }

    #[test]
    fn tags_are_case_insensitive_and_bom_is_stripped() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(
            b"<MOVIE><Title>  Inception  </Title><ORIGINALTITLE>Inception</ORIGINALTITLE>\
              <YEAR>2010</YEAR><UNIQUEID TYPE=\"TMDB\">27205</UNIQUEID>\
              <UniqueId Type=\"Imdb\">tt1375666</UniqueId></MOVIE>",
        );
        let metadata = parse_nfo_bytes(&bytes);
        assert_eq!(metadata.title.as_deref(), Some("Inception"));
        assert_eq!(metadata.original_title.as_deref(), Some("Inception"));
        assert_eq!(metadata.year, Some(2010));
        assert_eq!(metadata.tmdb_id.as_deref(), Some("27205"));
        assert_eq!(metadata.imdb_id.as_deref(), Some("tt1375666"));
    }

    #[test]
    fn first_occurrence_wins_and_empty_values_are_ignored() {
        let metadata = parse_nfo_bytes(
            b"<title>First</title><title>Second</title><year>2001</year><year>2002</year>\
              <season>3</season><season>4</season>",
        );
        assert_eq!(metadata.title.as_deref(), Some("First"));
        assert_eq!(metadata.year, Some(2001));
        assert_eq!(metadata.season, Some(3));

        let metadata = parse_nfo_bytes(b"<title>  </title><title>Later</title>");
        assert_eq!(metadata.title.as_deref(), Some("Later"));

        let metadata =
            parse_nfo_bytes(b"<year>unknown</year><season>999999999999999999999</season>");
        assert_eq!(metadata.year, None);
        assert_eq!(metadata.season, None);
    }

    #[test]
    fn tolerates_invalid_utf8_truncated_and_empty_input() {
        assert_eq!(parse_nfo_bytes(b""), NfoMetadata::default());
        assert_eq!(parse_nfo_bytes(b"   \n\t "), NfoMetadata::default());
        assert_eq!(parse_nfo_bytes(b"<<<>>><"), NfoMetadata::default());

        let metadata = parse_nfo_bytes(b"<movie><title>Bad \xFF\xFE Bytes</title><plot>Truncated");
        let title = metadata.title.expect("title is extracted");
        assert!(title.starts_with("Bad "));
        assert!(title.ends_with(" Bytes"));
        assert!(title.contains('\u{FFFD}'));
        assert_eq!(metadata.plot, None);

        let metadata = parse_nfo_bytes(b"<movie><title>Never closed");
        assert_eq!(metadata.title, None);

        let metadata =
            parse_nfo_bytes(b"<movie><title>Before<!-- comment -->After</title></movie>");
        assert_eq!(metadata.title.as_deref(), Some("BeforeAfter"));

        let metadata = parse_nfo_bytes(b"</movie><movie><title>After close</title></movie>");
        assert_eq!(metadata.title.as_deref(), Some("After close"));
    }

    #[test]
    fn values_are_capped_to_reasonable_length() {
        let long = "a".repeat(MAX_NFO_VALUE_CHARS + 500);
        let xml = format!("<movie><title>{long}</title><plot>{long}</plot></movie>");
        let metadata = parse_nfo_bytes(xml.as_bytes());
        assert_eq!(
            metadata.title.as_deref().map(str::len),
            Some(MAX_NFO_VALUE_CHARS)
        );
        assert_eq!(
            metadata.plot.as_deref().map(str::len),
            Some(MAX_NFO_VALUE_CHARS)
        );
    }

    #[test]
    fn reads_nfo_file_and_rejects_oversized_or_non_regular() {
        let dir = temp_dir("read");
        let path = dir.join("movie.nfo");
        std::fs::write(
            &path,
            b"<movie><title>Hello</title><year>2024</year></movie>",
        )
        .expect("write nfo");
        let metadata = read_nfo_file(&path).expect("read nfo");
        assert_eq!(metadata.title.as_deref(), Some("Hello"));
        assert_eq!(metadata.year, Some(2024));

        let boundary = dir.join("boundary.nfo");
        let mut payload = b"<title>ok</title>".to_vec();
        payload.resize(MAX_NFO_BYTES, b' ');
        std::fs::write(&boundary, &payload).expect("write boundary nfo");
        assert_eq!(
            read_nfo_file(&boundary)
                .expect("boundary accepted")
                .title
                .as_deref(),
            Some("ok")
        );

        let big = dir.join("big.nfo");
        let payload = vec![b'a'; MAX_NFO_BYTES + 1];
        std::fs::write(&big, &payload).expect("write big nfo");
        assert!(matches!(read_nfo_file(&big), Err(EmbyError::BadRequest)));

        let missing = dir.join("missing.nfo");
        assert!(matches!(read_nfo_file(&missing), Err(EmbyError::Io(_))));

        let subdir = dir.join("folder.nfo");
        std::fs::create_dir_all(&subdir).expect("create dir");
        assert!(matches!(read_nfo_file(&subdir), Err(EmbyError::BadRequest)));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_nfo_file() {
        let dir = temp_dir("symlink");
        let target = dir.join("real.nfo");
        std::fs::write(&target, b"<title>Secret</title>").expect("write target");
        let link = dir.join("link.nfo");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        assert!(read_nfo_file(&link).is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn parses_256k_angle_brackets_in_linear_time() {
        let payload = vec![b'<'; MAX_NFO_BYTES];
        let started = std::time::Instant::now();
        let metadata = parse_nfo_bytes(&payload);
        let elapsed = started.elapsed();
        assert_eq!(metadata, NfoMetadata::default());
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "all-'<' 256 KiB parse took {elapsed:?}, expected < 50ms"
        );
    }

    #[cfg(unix)]
    #[test]
    fn contained_reader_rejects_symlink_components_inside_root() {
        let dir = temp_dir("contained-symlink");
        let root = dir.join("root");
        let real_dir = root.join("real");
        std::fs::create_dir_all(&real_dir).expect("real dir");
        std::fs::write(real_dir.join("movie.nfo"), b"<title>Inside</title>").expect("write nfo");
        std::os::unix::fs::symlink(&real_dir, root.join("alias")).expect("dir symlink");
        assert_eq!(
            read_nfo_file_contained(&root, &real_dir.join("movie.nfo"))
                .expect("direct read")
                .title
                .as_deref(),
            Some("Inside")
        );
        assert!(
            read_nfo_file_contained(&root, &root.join("alias").join("movie.nfo")).is_err(),
            "symlinked parent inside root must be rejected"
        );
        let outside = dir.join("outside.nfo");
        std::fs::write(&outside, b"<title>Outside</title>").expect("outside");
        assert!(read_nfo_file_contained(&root, &outside).is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn multibyte_tag_names_never_panic_at_every_max_tag_name_offset() {
        // Round 2 C1 复现：64 字节标签名上限恰好在多字节字符中间截断时，
        // 旧实现会 `&text[name_start..cursor]` / `&text[cursor..]` panic。
        for multibyte in ["é", "中", "🎬"] {
            for prefix_len in 62..=66_usize {
                let name = format!("{}{multibyte}", "a".repeat(prefix_len));
                let documents = [
                    format!("<title><{name}></title>"),
                    format!("<title>ok</title><{name}>x</{name}><plot>p</plot>"),
                    format!("<title>ok</title></{name}><plot>p</plot>"),
                    format!("<title>ok</title><!-- {name} --><plot>p</plot>"),
                    format!("<title><![CDATA[{name}]]></title><plot>p</plot>"),
                    format!("<title>&amp;{name};</title><plot>p</plot>"),
                    format!("<title><{name}/></title><plot>p</plot>"),
                ];
                for document in documents {
                    let result = std::panic::catch_unwind(|| parse_nfo_bytes(document.as_bytes()));
                    assert!(
                        result.is_ok(),
                        "parser panicked for prefix_len={prefix_len} multibyte={multibyte} document={document:?}"
                    );
                }
            }
        }
        // 明确的原始 repro 形态。
        let document = format!("<title><{}é></title>", "a".repeat(63));
        let metadata = parse_nfo_bytes(document.as_bytes());
        assert_eq!(metadata, NfoMetadata::default());
    }

    #[test]
    fn deterministic_adversarial_utf8_xml_fuzz_never_panics() {
        // 固定种子的确定性 fuzz：覆盖标签/属性/注释/CDATA/实体/多字节字符混合，
        // 断言 500+ 个对抗输入全部零 panic。
        let alphabet: &[&str] = &[
            "<", ">", "/", "!", "-", "[", "]", "?", "&", ";", "#", "\"", "'", "=", " ", "\n", "a",
            "b", "s", "e", "1", "9", "amp", "lt", "quot", "CDATA", "<!--", "-->", "]]>", "é", "中",
            "🎬", "\u{FEFF}", "\u{FFFD}", "title", "uniqueid", "type",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for iteration in 0..600_u32 {
            let token_count = 1 + usize::try_from(next() % 48).expect("token count fits");
            let mut input = String::new();
            for _ in 0..token_count {
                let index =
                    usize::try_from(next() % u64::try_from(alphabet.len()).expect("alphabet fits"))
                        .expect("index fits");
                input.push_str(alphabet[index]);
            }
            // 额外在长 ASCII 标签名后拼接多字节字符，命中 MAX_TAG_NAME_BYTES 边界。
            if iteration % 5 == 0 {
                let prefix = "a".repeat(usize::try_from(58 + next() % 10).expect("len fits"));
                input.push('<');
                input.push_str(&prefix);
                input.push_str(["é", "中", "🎬"][usize::try_from(next() % 3).expect("index fits")]);
                input.push_str("></title><title>x</title>");
            }
            let result = std::panic::catch_unwind(|| parse_nfo_bytes(input.as_bytes()));
            assert!(
                result.is_ok(),
                "parser panicked on fuzz iteration {iteration}: {input:?}"
            );
        }
    }
}
