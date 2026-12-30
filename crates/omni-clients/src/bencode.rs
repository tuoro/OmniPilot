//! 种子文件的 bencode 校验、info-hash 计算与 magnet 链接解析。
//!
//! 解析器不构建完整 AST，只做严格校验并提取 `info` 字典中的少量字段。info-hash
//! 直接对原始字节切片计算，不重新编码，因此与种子文件中的 key 顺序无关。字典键
//! 要求唯一但不要求字典序（真实种子并不总是排序），容器嵌套上限为
//! [`MAX_BENCODE_DEPTH`] 层，输入上限为 [`MAX_BENCODE_BYTES`] 字节。

use std::ops::Range;

use sha1::{Digest, Sha1};
use sha2::Sha256;
use url::Url;

/// 单个 bencode 文档允许的最大字节数（4 MiB）。
pub const MAX_BENCODE_BYTES: usize = 4 * 1024 * 1024;

/// bencode 容器的最大嵌套层数；顶层字典记为第 1 层。
pub const MAX_BENCODE_DEPTH: usize = 64;

/// `file tree` 中允许的最大文件数。
pub const MAX_TORRENT_FILES: usize = 100_000;

/// 种子名称允许的最大字节数。
const MAX_NAME_BYTES: usize = 4096;

/// 从 `.torrent` 字节解析出的基本信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMeta {
    /// v1/hybrid 种子为 40 位小写 SHA-1 hex；仅 v2 种子为 64 位小写 SHA-256 hex。
    pub info_hash: String,
    /// `meta version == 2` 时的 64 位小写 SHA-256 hex（含 hybrid 与 v2-only）；v1 为 `None`。
    pub info_hash_v2: Option<String>,
    /// `info["name.utf-8"]`，缺失时回退到 `info["name"]`。
    pub name: String,
    /// 单文件为 `info["length"]`；多文件为 `info["files"][*]["length"]` 之和。
    pub size_bytes: u64,
}

/// 只做校验与 `info` 范围记录的递归下降 bencode 解析器。
struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    info_range: Option<Range<usize>>,
}

impl<'a> Parser<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            pos: 0,
            info_range: None,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    /// 校验并跳过一个 bencode 值；`depth` 是容器嵌套层数（顶层为 1）。
    fn parse_value(&mut self, depth: usize) -> Result<(), String> {
        let Some(byte) = self.peek() else {
            return Err("unexpected end of bencode data".to_owned());
        };
        match byte {
            b'i' => {
                self.parse_integer()?;
            }
            b'l' => {
                self.enter_container(depth)?;
                while self.peek() != Some(b'e') {
                    self.parse_value(depth + 1)?;
                }
                self.pos += 1;
            }
            b'd' => {
                self.enter_container(depth)?;
                let mut keys: Vec<&'a [u8]> = Vec::new();
                while self.peek() != Some(b'e') {
                    let key = self.parse_bytes()?;
                    keys.push(key);
                    let value_start = self.pos;
                    self.parse_value(depth + 1)?;
                    if depth == 1 && key == b"info" {
                        if self.input.get(value_start) != Some(&b'd') {
                            return Err("torrent info must be a bencode dictionary".to_owned());
                        }
                        self.info_range = Some(value_start..self.pos);
                    }
                }
                self.pos += 1;
                // 只拒绝重复键，不要求字典序；排序一份引用即可线性对数地查重。
                keys.sort_unstable();
                if keys.windows(2).any(|pair| pair[0] == pair[1]) {
                    return Err("duplicate bencode dictionary key".to_owned());
                }
            }
            b'0'..=b'9' => {
                self.parse_bytes()?;
            }
            _ => return Err("invalid bencode value".to_owned()),
        }
        Ok(())
    }

    fn enter_container(&mut self, depth: usize) -> Result<(), String> {
        if depth > MAX_BENCODE_DEPTH {
            return Err(format!(
                "bencode nesting exceeds {MAX_BENCODE_DEPTH} levels"
            ));
        }
        self.pos += 1;
        Ok(())
    }

    /// 解析 `i<整数>e`，拒绝前导零、`-0`、非数字与 i64 溢出。
    fn parse_integer(&mut self) -> Result<i64, String> {
        if self.peek() != Some(b'i') {
            return Err("expected a bencode integer".to_owned());
        }
        let start = self.pos + 1;
        let Some(offset) = self.input[start..].iter().position(|&byte| byte == b'e') else {
            return Err("unterminated bencode integer".to_owned());
        };
        let end = start + offset;
        let body = &self.input[start..end];
        self.pos = end + 1;
        let (negative, digits) = match body.split_first() {
            Some((b'-', rest)) => (true, rest),
            _ => (false, body),
        };
        if digits.is_empty() {
            return Err("empty bencode integer".to_owned());
        }
        if digits.len() > 1 && digits[0] == b'0' {
            return Err("bencode integer must not have leading zeros".to_owned());
        }
        let mut magnitude: i128 = 0;
        for &digit in digits {
            if !digit.is_ascii_digit() {
                return Err("bencode integer contains a non-digit".to_owned());
            }
            magnitude = magnitude
                .checked_mul(10)
                .and_then(|value| value.checked_add(i128::from(digit - b'0')))
                .ok_or_else(|| "bencode integer overflows".to_owned())?;
        }
        if negative && magnitude == 0 {
            return Err("bencode integer must not be negative zero".to_owned());
        }
        let value = if negative { -magnitude } else { magnitude };
        i64::try_from(value)
            .map_err(|_| "bencode integer overflows a 64-bit signed integer".to_owned())
    }

    /// 解析 `<长度>:<字节>` 并返回内容切片；拒绝前导零与越界长度。
    fn parse_bytes(&mut self) -> Result<&'a [u8], String> {
        let start = self.pos;
        while self.input.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        if self.peek() != Some(b':') {
            return Err("invalid bencode byte-string length".to_owned());
        }
        let digits = &self.input[start..self.pos];
        if digits.is_empty() {
            return Err("invalid bencode byte-string length".to_owned());
        }
        if digits.len() > 1 && digits[0] == b'0' {
            return Err("bencode byte-string length must not have leading zeros".to_owned());
        }
        let length = digits
            .iter()
            .try_fold(0_usize, |acc, &digit| {
                acc.checked_mul(10)?.checked_add(usize::from(digit - b'0'))
            })
            .ok_or_else(|| "bencode byte-string length overflows".to_owned())?;
        self.pos += 1;
        let end = self
            .pos
            .checked_add(length)
            .ok_or_else(|| "bencode byte string exceeds the input".to_owned())?;
        let content = self
            .input
            .get(self.pos..end)
            .ok_or_else(|| "bencode byte string is truncated".to_owned())?;
        self.pos = end;
        Ok(content)
    }

    /// 解析并校验 `files[*].path`：非空列表，每段为非空合法 UTF-8 且不得包含
    /// 路径分隔符、NUL/控制字符、`.` 或 `..`。
    fn parse_path_list(&mut self) -> Result<(), String> {
        if self.peek() != Some(b'l') {
            return Err("torrent file path must be a list".to_owned());
        }
        self.pos += 1;
        let mut count = 0usize;
        while self.peek() != Some(b'e') {
            let segment = self.parse_bytes()?;
            validate_path_segment(segment)?;
            count += 1;
        }
        self.pos += 1;
        if count == 0 {
            return Err("torrent file path must not be empty".to_owned());
        }
        Ok(())
    }

    /// 在已校验的 `info` 字典内遍历 `files` 列表（位于第 3 层）并累加长度。
    fn parse_files(&mut self) -> Result<u64, String> {
        if self.peek() != Some(b'l') {
            return Err("torrent files must be a list".to_owned());
        }
        self.pos += 1;
        let mut total: u64 = 0;
        let mut count = 0usize;
        while self.peek() != Some(b'e') {
            if self.peek() != Some(b'd') {
                return Err("torrent file entry must be a dictionary".to_owned());
            }
            self.pos += 1;
            let mut length: Option<i64> = None;
            let mut has_path = false;
            while self.peek() != Some(b'e') {
                let key = self.parse_bytes()?;
                if key == b"length" {
                    length = Some(self.parse_integer()?);
                } else if key == b"path" || key == b"path.utf-8" {
                    // 两个路径字段只要出现就必须各自通过同一套严格校验；不能因
                    // 另一个字段安全而放行恶意 fallback。
                    self.parse_path_list()?;
                    has_path = true;
                } else {
                    // 文件条目字典位于第 4 层，其值位于第 5 层。
                    self.parse_value(5)?;
                }
            }
            self.pos += 1;
            if !has_path {
                return Err("torrent file entry is missing path".to_owned());
            }
            let length = length.ok_or_else(|| "torrent file entry is missing length".to_owned())?;
            let length = u64::try_from(length)
                .map_err(|_| "torrent file length must not be negative".to_owned())?;
            total = total
                .checked_add(length)
                .ok_or_else(|| "torrent size overflows u64".to_owned())?;
            count += 1;
        }
        self.pos += 1;
        if count == 0 {
            return Err("torrent files list must not be empty".to_owned());
        }
        Ok(total)
    }

    /// 解析 `file tree` 目录字典（`info` 内为第 3 层），返回其下文件总大小。
    ///
    /// 非空 key 是路径段，空 key `""` 是叶子文件标记。目录节点必须至少包含一个
    /// 文件，文件节点不得再包含子目录；文件数受 [`MAX_TORRENT_FILES`] 限制。
    fn parse_file_tree(&mut self, depth: usize, file_count: &mut usize) -> Result<u64, String> {
        if self.peek() != Some(b'd') {
            return Err("torrent file tree node must be a dictionary".to_owned());
        }
        self.enter_container(depth)?;
        let files_before = *file_count;
        let mut total: u64 = 0;
        let mut has_file = false;
        let mut has_children = false;
        while self.peek() != Some(b'e') {
            let key = self.parse_bytes()?;
            if key.is_empty() {
                if depth == 3 {
                    return Err("torrent file tree root must not be a file".to_owned());
                }
                if has_file || has_children {
                    return Err(
                        "torrent file tree node must not contain both a file and directories"
                            .to_owned(),
                    );
                }
                has_file = true;
                let length = self.parse_file_tree_attributes(depth + 1)?;
                total = total
                    .checked_add(length)
                    .ok_or_else(|| "torrent size overflows u64".to_owned())?;
                *file_count = file_count.saturating_add(1);
                if *file_count > MAX_TORRENT_FILES {
                    return Err(format!(
                        "torrent file tree contains too many files (limit {MAX_TORRENT_FILES})"
                    ));
                }
            } else {
                if has_file {
                    return Err(
                        "torrent file tree node must not contain both a file and directories"
                            .to_owned(),
                    );
                }
                has_children = true;
                validate_path_segment(key)?;
                let child = self.parse_file_tree(depth + 1, file_count)?;
                total = total
                    .checked_add(child)
                    .ok_or_else(|| "torrent size overflows u64".to_owned())?;
            }
        }
        self.pos += 1;
        if *file_count == files_before {
            return Err(if depth == 3 {
                "torrent file tree must contain at least one file".to_owned()
            } else {
                "torrent file tree contains an empty directory".to_owned()
            });
        }
        Ok(total)
    }

    /// 解析 `file tree` 叶子节点的属性字典（`""` 对应的值）。
    fn parse_file_tree_attributes(&mut self, depth: usize) -> Result<u64, String> {
        if self.peek() != Some(b'd') {
            return Err("torrent file tree file attributes must be a dictionary".to_owned());
        }
        self.enter_container(depth)?;
        let mut length: Option<i64> = None;
        let mut has_pieces_root = false;
        while self.peek() != Some(b'e') {
            let key = self.parse_bytes()?;
            match key {
                b"length" => {
                    if self.peek() != Some(b'i') {
                        return Err("torrent file tree file length must be an integer".to_owned());
                    }
                    length = Some(self.parse_integer()?);
                }
                b"pieces root" => {
                    if !self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
                        return Err(
                            "torrent file tree pieces root must be a 32-byte string".to_owned()
                        );
                    }
                    let root = self.parse_bytes()?;
                    if root.len() != 32 {
                        return Err(
                            "torrent file tree pieces root must be exactly 32 bytes".to_owned()
                        );
                    }
                    has_pieces_root = true;
                }
                _ => self.parse_value(depth + 1)?,
            }
        }
        self.pos += 1;
        let length = length.ok_or_else(|| "torrent file tree file is missing length".to_owned())?;
        let length = u64::try_from(length)
            .map_err(|_| "torrent file tree file length must not be negative".to_owned())?;
        if length > 0 && !has_pieces_root {
            return Err("torrent file tree file is missing pieces root".to_owned());
        }
        Ok(length)
    }
}

fn is_windows_reserved_name(text: &str) -> bool {
    let stem = text.split('.').next().unwrap_or(text).to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

fn validate_component_safety(text: &str, label: &str) -> Result<(), String> {
    if text.is_empty() || text == "." || text == ".." || text.ends_with('.') || text.ends_with(' ')
    {
        return Err(format!("torrent {label} is invalid"));
    }
    if text
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch == ':' || ch == '\0' || ch.is_control())
    {
        return Err(format!("torrent {label} contains forbidden characters"));
    }
    if is_windows_reserved_name(text) {
        return Err(format!(
            "torrent {label} uses a reserved Windows device name"
        ));
    }
    Ok(())
}

fn validate_path_segment(segment: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(segment)
        .map_err(|_| "torrent path segment is not valid UTF-8".to_owned())?;
    validate_component_safety(text, "path segment")
}

fn validate_root_name(name: &str) -> Result<(), String> {
    validate_component_safety(name, "name")
}

fn validate_name_field(bytes: &[u8], label: &str) -> Result<String, String> {
    if bytes.is_empty() {
        return Err(format!("torrent {label} must not be empty"));
    }
    if bytes.len() > MAX_NAME_BYTES {
        return Err(format!("torrent {label} exceeds {MAX_NAME_BYTES} bytes"));
    }
    let name = std::str::from_utf8(bytes)
        .map_err(|_| format!("torrent {label} is not valid UTF-8"))?
        .to_owned();
    validate_root_name(&name)?;
    Ok(name)
}

/// `info` 字典中与 [`TorrentMeta`] 相关的字段（均为可选，交由调用方判定）。
struct InfoFields<'a> {
    name: Option<&'a [u8]>,
    name_utf8: Option<&'a [u8]>,
    length: Option<i64>,
    files_size: Option<u64>,
    file_tree_size: Option<u64>,
    piece_length: Option<i64>,
    meta_version: Option<i64>,
    pieces_len: Option<usize>,
}

/// 在已经过完整校验的 `info` 字典上二次遍历，提取名称、大小与版本字段。
fn parse_info(info: &[u8]) -> Result<InfoFields<'_>, String> {
    let mut parser = Parser::new(info);
    parser.pos = 1; // 跳过字典起始的 'd'
    let mut fields = InfoFields {
        name: None,
        name_utf8: None,
        length: None,
        files_size: None,
        file_tree_size: None,
        piece_length: None,
        meta_version: None,
        pieces_len: None,
    };
    let mut file_count = 0usize;
    while parser.peek() != Some(b'e') {
        let key = parser.parse_bytes()?;
        match key {
            b"name" => fields.name = Some(parser.parse_bytes()?),
            b"name.utf-8" => fields.name_utf8 = Some(parser.parse_bytes()?),
            b"length" => fields.length = Some(parser.parse_integer()?),
            b"meta version" => fields.meta_version = Some(parser.parse_integer()?),
            b"files" => fields.files_size = Some(parser.parse_files()?),
            b"file tree" => {
                fields.file_tree_size = Some(parser.parse_file_tree(3, &mut file_count)?);
            }
            b"piece length" => {
                // v1 兼容：非整数 piece length 仍按通用值校验，只在 v2 矩阵中拒绝。
                if parser.peek() == Some(b'i') {
                    fields.piece_length = Some(parser.parse_integer()?);
                } else {
                    parser.parse_value(3)?;
                }
            }
            b"pieces" => {
                let pieces = parser.parse_bytes()?;
                if pieces.is_empty() {
                    return Err("torrent pieces must not be empty".to_owned());
                }
                if pieces.len() % 20 != 0 {
                    return Err("torrent pieces length must be a multiple of 20".to_owned());
                }
                fields.pieces_len = Some(pieces.len());
            }
            _ => parser.parse_value(3)?,
        }
    }
    if let Some(version) = fields.meta_version {
        if version != 1 && version != 2 {
            return Err("unsupported torrent meta version".to_owned());
        }
    }
    Ok(fields)
}

/// 解析 `.torrent` 字节，返回 info-hash、名称与总大小。
///
/// 只接受顶层字典，必须完整消费输入，且同一字典内键唯一（不要求按字典序排列，
/// 以兼容真实种子）；所有嵌套值都会被校验。`info` 哈希直接取自原始输入切片，
/// 不重新编码。名称取 `info["name.utf-8"]`（存在时必须是合法 UTF-8），否则取
/// `info["name"]`。
///
/// 版本矩阵：`meta version` 缺失或为 1 时是 v1（必须有 `pieces`、不得有
/// `file tree`，`length` 与 `files` 恰一）；`meta version == 2` 时必须有合法
/// `piece length` 与 `file tree`，无 `pieces` 为 v2-only（主 hash 为 SHA-256，
/// 总大小取自 `file tree`，不得带 `length`/`files`），有 `pieces` 为 hybrid
/// （主 hash 为 SHA-1，`info_hash_v2` 为 SHA-256，名称与大小取 v1 字段）。
/// 错误信息只说明失败原因，不回显种子内容。
pub fn parse_torrent(bytes: &[u8]) -> Result<TorrentMeta, String> {
    if bytes.is_empty() {
        return Err("torrent is empty".to_owned());
    }
    if bytes.len() > MAX_BENCODE_BYTES {
        return Err(format!("torrent exceeds {MAX_BENCODE_BYTES} bytes"));
    }
    if bytes.first() != Some(&b'd') {
        return Err("torrent top-level value must be a dictionary".to_owned());
    }
    let mut parser = Parser::new(bytes);
    parser.parse_value(1)?;
    if parser.pos != bytes.len() {
        return Err("trailing bytes after the top-level bencode value".to_owned());
    }
    let range = parser
        .info_range
        .ok_or_else(|| "torrent is missing the info dictionary".to_owned())?;
    let info = &bytes[range];
    let fields = parse_info(info)?;
    let name_utf8 = match fields.name_utf8 {
        Some(bytes) => Some(validate_name_field(bytes, "name.utf-8")?),
        None => None,
    };
    let name_fallback = match fields.name {
        Some(bytes) => Some(validate_name_field(bytes, "name")?),
        None => None,
    };
    let name = name_utf8
        .or(name_fallback)
        .ok_or_else(|| "torrent info is missing name".to_owned())?;
    let version = fields.meta_version.unwrap_or(1);
    let info_hash;
    let size_bytes;
    let v2_hash;
    match version {
        2 => {
            let piece_length = fields
                .piece_length
                .ok_or_else(|| "torrent v2 info is missing piece length".to_owned())?;
            if piece_length <= 0 {
                return Err("torrent piece length must be positive".to_owned());
            }
            if piece_length < 16_384 {
                return Err("torrent piece length must be at least 16384".to_owned());
            }
            if !(piece_length as u64).is_power_of_two() {
                return Err("torrent piece length must be a power of two".to_owned());
            }
            let tree_size = fields
                .file_tree_size
                .ok_or_else(|| "torrent v2 info is missing file tree".to_owned())?;
            let v2 = hex_lower(Sha256::digest(info).as_slice());
            if fields.pieces_len.is_none() {
                // v2-only：长度/文件列表是 v1 字段，必须缺席；总大小来自 file tree。
                if fields.length.is_some() || fields.files_size.is_some() {
                    return Err("torrent v2-only info must not contain length or files".to_owned());
                }
                info_hash = v2.clone();
                size_bytes = tree_size;
            } else {
                // hybrid：v1 字段是名称/大小兼容权威，不比较 v1 与 v2 总大小
                // （BEP 47 padding 文件会让两者合法地不同）。
                let size = match (fields.length, fields.files_size) {
                    (Some(_), Some(_)) => {
                        return Err(
                            "torrent info must not contain both length and files".to_owned()
                        );
                    }
                    (Some(length), None) => u64::try_from(length)
                        .map_err(|_| "torrent length must not be negative".to_owned())?,
                    (None, Some(size)) => size,
                    (None, None) => {
                        return Err("torrent info has neither length nor files".to_owned());
                    }
                };
                info_hash = hex_lower(Sha1::digest(info).as_slice());
                size_bytes = size;
            }
            v2_hash = Some(v2);
        }
        1 => {
            if fields.file_tree_size.is_some() {
                return Err("torrent v1 info must not contain file tree".to_owned());
            }
            let size = match (fields.length, fields.files_size) {
                (Some(_), Some(_)) => {
                    return Err("torrent info must not contain both length and files".to_owned());
                }
                (Some(length), None) => u64::try_from(length)
                    .map_err(|_| "torrent length must not be negative".to_owned())?,
                (None, Some(size)) => size,
                (None, None) => {
                    return Err("torrent info has neither length nor files".to_owned());
                }
            };
            if fields.pieces_len.is_none() {
                return Err("torrent v1 info is missing pieces".to_owned());
            }
            info_hash = hex_lower(Sha1::digest(info).as_slice());
            size_bytes = size;
            v2_hash = None;
        }
        _ => return Err("unsupported torrent meta version".to_owned()),
    }
    Ok(TorrentMeta {
        info_hash,
        info_hash_v2: v2_hash,
        name,
        size_bytes,
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn is_hex_of_len(raw: &str, len: usize) -> bool {
    raw.len() == len && raw.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    if value.get(..prefix.len())?.eq_ignore_ascii_case(prefix) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

fn base32_digit(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a'),
        b'2'..=b'7' => Some(byte - b'2' + 26),
        _ => None,
    }
}

/// 把 32 位 RFC 4648 base32（大小写不敏感、无填充）解码为 20 字节。
fn decode_base32_infohash(raw: &str) -> Option<[u8; 20]> {
    if raw.len() != 32 {
        return None;
    }
    let mut out = [0_u8; 20];
    // 长度已限定为 32：`.chunks(8)` 恰好给出 4 个完整的 8 字符块。
    for (chunk_index, chunk) in raw.as_bytes().chunks(8).enumerate() {
        let mut buffer = 0_u64;
        for &byte in chunk {
            buffer = (buffer << 5) | u64::from(base32_digit(byte)?);
        }
        let base = chunk_index * 5;
        for (offset, slot) in out[base..base + 5].iter_mut().enumerate() {
            *slot = (buffer >> (32 - 8 * offset)) as u8;
        }
    }
    Some(out)
}

/// 解析单个 `xt` 值：`urn:btih:`（40 hex 或 32 base32）或 `urn:btmh:`（64 hex）。
fn parse_xt(value: &str) -> Option<String> {
    if let Some(rest) = strip_ascii_prefix_ignore_case(value, "urn:btih:") {
        if is_hex_of_len(rest, 40) {
            return Some(rest.to_ascii_lowercase());
        }
        return decode_base32_infohash(rest).map(|bytes| hex_lower(&bytes));
    }
    let rest = strip_ascii_prefix_ignore_case(value, "urn:btmh:")?;
    let hash = if is_hex_of_len(rest, 64) {
        rest
    } else if rest.len() == 68 && rest.starts_with("1220") {
        rest.get(4..)?
    } else {
        return None;
    };
    is_hex_of_len(hash, 64).then(|| hash.to_ascii_lowercase())
}

/// 从 magnet 链接的 `xt` 参数中提取 info-hash（小写十六进制）。
///
/// `xt` 可重复，按出现顺序返回第一个合法值（参数名大小写不敏感）。支持
/// `urn:btih:` 的 40 位十六进制或 32 位 base32（RFC 4648，大小写不敏感），以及
/// `urn:btmh:` 的 64 位十六进制（可带 `1220` 多哈希前缀，返回去掉前缀的 64 位）。
/// 非法长度、非十六进制内容与其他前缀一律忽略；没有合法值时返回 `None`。
#[must_use]
pub fn parse_magnet_infohash(uri: &str) -> Option<String> {
    parse_magnet_infohashes(uri).into_iter().next()
}

/// 解析 magnet 链接并拒绝多个冲突的 `btih` / `btmh`。
///
/// BEP-9 / BEP-52 合法单种磁力链最多包含一个去重后的 `btih`（40 位）与一个
/// 去重后的 `btmh`（64 位）；出现两个及以上不同的同类 hash 时返回错误。
pub fn parse_magnet_infohashes_checked(uri: &str) -> Result<Vec<String>, String> {
    let hashes = parse_magnet_infohashes(uri);
    let btih_count = hashes.iter().filter(|hash| hash.len() == 40).count();
    let btmh_count = hashes.iter().filter(|hash| hash.len() == 64).count();
    if btih_count > 1 || btmh_count > 1 {
        return Err("磁力链包含多个冲突的 info hash".to_owned());
    }
    Ok(hashes)
}

/// 从 magnet 链接中按出现顺序提取**所有**合法 info-hash（小写、去重）。
///
/// 多个 `xt`（例如同时带 `urn:btih:` 与 `urn:btmh:` 的 hybrid 链接）全部保留，
/// 供下载器预查时逐一/合并匹配，避免仅取首个 hash 被其他 xt 绕过。
#[must_use]
pub fn parse_magnet_infohashes(uri: &str) -> Vec<String> {
    let Ok(parsed) = Url::parse(uri.trim()) else {
        return Vec::new();
    };
    if !parsed.scheme().eq_ignore_ascii_case("magnet") {
        return Vec::new();
    }
    let mut hashes: Vec<String> = Vec::new();
    for (key, value) in parsed.query_pairs() {
        if key.eq_ignore_ascii_case("xt") {
            if let Some(hash) = parse_xt(&value) {
                if !hashes.contains(&hash) {
                    hashes.push(hash);
                }
            }
        }
    }
    hashes
}

/// 规范化 API 路径中的 info-hash：只接受 40 或 64 位 ASCII 十六进制并转小写。
#[must_use]
pub fn normalize_info_hash(raw: &str) -> Option<String> {
    (is_hex_of_len(raw, 40) || is_hex_of_len(raw, 64)).then(|| raw.to_ascii_lowercase())
}

/// `raw` 是否为合法的 40 或 64 位十六进制 info-hash。
#[must_use]
pub fn is_valid_info_hash(raw: &str) -> bool {
    is_hex_of_len(raw, 40) || is_hex_of_len(raw, 64)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_BENCODE_BYTES, MAX_BENCODE_DEPTH, MAX_TORRENT_FILES, hex_lower, is_valid_info_hash,
        normalize_info_hash, parse_magnet_infohash, parse_magnet_infohashes,
        parse_magnet_infohashes_checked, parse_torrent,
    };
    use sha1::{Digest, Sha1};
    use sha2::Sha256;

    const SINGLE_INFO: &[u8] =
        b"d6:lengthi12345e4:name8:test.bin12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
    const SINGLE_SHA1: &str = "2ede9f0ee76b22436799717e2f820d83e9c2e99e";

    const MULTI_INFO_UNSORTED: &[u8] = b"d4:name8:test.dir5:filesld6:lengthi100e4:pathl5:a.txteed6:lengthi250e4:pathl3:sub5:b.bineee12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
    const MULTI_INFO_SORTED: &[u8] = b"d5:filesld6:lengthi100e4:pathl5:a.txteed6:lengthi250e4:pathl3:sub5:b.bineee4:name8:test.dir12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
    const MULTI_SHA1: &str = "d9a6c82000fcdcb0621426ef0e47521462e27101";
    const MULTI_SORTED_SHA1: &str = "7c2a120b6b389e1c26cc321baeaeb956628cd3b4";

    const UTF8_INFO: &[u8] = b"d6:lengthi42e4:name8:fallback10:name.utf-813:preferred.bin12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
    // BEP 52 v2-only：单文件 file tree，无 pieces，无 v1 length/files。
    const V2_INFO: &[u8] = b"d9:file treed7:v2.filed0:d6:lengthi2048e11:pieces root32:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaeee12:meta versioni2e4:name7:v2.file12:piece lengthi16384ee";
    // BEP 52 hybrid：v1 总大小 2048 含 BEP 47 padding 文件，v2 file tree 只有 1024 字节。
    const HYBRID_INFO: &[u8] = b"d9:file treed9:movie.bind0:d6:lengthi1024e11:pieces root32:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaeee5:filesld6:lengthi1024e4:pathl9:movie.bineed6:lengthi1024e4:pathl4:.pad4:1024eee12:meta versioni2e4:name7:v2.file12:piece lengthi16384e6:pieces20:0123456789abcdefghije";

    const HASH_HEX: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER_HEX: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const HASH_BASE32: &str = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";

    fn wrap_info(info: &[u8]) -> Vec<u8> {
        let mut torrent = b"d4:info".to_vec();
        torrent.extend_from_slice(info);
        torrent.push(b'e');
        torrent
    }

    fn single_file_torrent() -> Vec<u8> {
        let mut torrent = b"d8:announce30:http://tracker.example.com/ann4:info".to_vec();
        torrent.extend_from_slice(SINGLE_INFO);
        torrent.push(b'e');
        torrent
    }

    fn expect_err(bytes: &[u8], needle: &str) {
        let error = parse_torrent(bytes).expect_err("torrent must be rejected");
        assert!(
            error.contains(needle),
            "expected error containing {needle:?}, got {error:?}"
        );
    }

    const PIECES_20: &[u8] = b"0123456789abcdefghij";
    const PIECES_ROOT_32: &[u8] = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn bencode_bytes(bytes: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", bytes.len()).into_bytes();
        out.extend_from_slice(bytes);
        out
    }

    fn bencode_int(value: i64) -> Vec<u8> {
        format!("i{value}e").into_bytes()
    }

    fn bencode_dict(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let mut out = vec![b'd'];
        for (key, value) in entries {
            out.extend_from_slice(&bencode_bytes(key));
            out.extend_from_slice(value);
        }
        out.push(b'e');
        out
    }

    /// 构造 `file tree` 叶子节点：`{"": {"length": ..., "pieces root": ...}}`。
    fn file_tree_leaf(length: i64, pieces_root: Option<&[u8]>) -> Vec<u8> {
        let mut attributes = vec![(b"length".as_slice(), bencode_int(length))];
        if let Some(root) = pieces_root {
            attributes.push((b"pieces root".as_slice(), bencode_bytes(root)));
        }
        file_tree_leaf_with_attributes(&attributes)
    }

    fn file_tree_leaf_with_attributes(attributes: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        bencode_dict(&[(b"".as_slice(), bencode_dict(attributes))])
    }

    /// 构造 v2-only info：名称 `test`、`meta version=2`、`piece length=16384`。
    fn v2_only_info(tree: Vec<u8>) -> Vec<u8> {
        bencode_dict(&[
            (b"file tree".as_slice(), tree),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
        ])
    }

    fn v2_only_torrent(tree: Vec<u8>) -> Vec<u8> {
        wrap_info(&v2_only_info(tree))
    }

    fn path_list(segments: &[&[u8]]) -> Vec<u8> {
        let mut out = b"l".to_vec();
        for segment in segments {
            out.extend_from_slice(&bencode_bytes(segment));
        }
        out.push(b'e');
        out
    }

    fn v1_file_entry(length: i64, path: Option<&[u8]>, path_utf8: Option<&[u8]>) -> Vec<u8> {
        let mut entries: Vec<(&[u8], Vec<u8>)> = vec![(b"length".as_slice(), bencode_int(length))];
        if let Some(path) = path {
            entries.push((b"path".as_slice(), path.to_vec()));
        }
        if let Some(path) = path_utf8 {
            entries.push((b"path.utf-8".as_slice(), path.to_vec()));
        }
        bencode_dict(&entries)
    }

    fn v1_files_info(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut files = b"l".to_vec();
        for entry in entries {
            files.extend_from_slice(entry);
        }
        files.push(b'e');
        bencode_dict(&[
            (b"files".as_slice(), files),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
            (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
        ])
    }

    #[test]
    fn parses_single_file_torrent_with_hardcoded_and_independent_sha1() {
        let meta = parse_torrent(&single_file_torrent()).expect("single-file torrent parses");
        assert_eq!(meta.info_hash, SINGLE_SHA1);
        assert_eq!(hex_lower(Sha1::digest(SINGLE_INFO).as_slice()), SINGLE_SHA1);
        assert_eq!(meta.info_hash.len(), 40);
        assert_eq!(meta.name, "test.bin");
        assert_eq!(meta.size_bytes, 12_345);
    }

    #[test]
    fn multi_file_torrent_sums_lengths_and_hashes_the_raw_info_slice() {
        let meta =
            parse_torrent(&wrap_info(MULTI_INFO_UNSORTED)).expect("multi-file torrent parses");
        assert_eq!(meta.info_hash, MULTI_SHA1);
        assert_eq!(
            hex_lower(Sha1::digest(MULTI_INFO_UNSORTED).as_slice()),
            MULTI_SHA1
        );
        // info 键未排序：按规范重排后哈希会不同，证明哈希的是原始切片而非重编码结果。
        assert_eq!(
            hex_lower(Sha1::digest(MULTI_INFO_SORTED).as_slice()),
            MULTI_SORTED_SHA1
        );
        assert_ne!(MULTI_SHA1, MULTI_SORTED_SHA1);
        assert_eq!(meta.name, "test.dir");
        assert_eq!(meta.size_bytes, 350);
    }

    #[test]
    fn name_utf8_wins_over_name() {
        let meta = parse_torrent(&wrap_info(UTF8_INFO)).expect("name.utf-8 torrent parses");
        assert_eq!(meta.name, "preferred.bin");
        assert_eq!(meta.size_bytes, 42);
        assert_eq!(meta.info_hash, "b03345b8423c9e8e172f3208ec2ccdeb306a70cc");
    }

    #[test]
    fn rejects_unsafe_paths_pieces_and_meta_versions() {
        let traversal_files = b"d5:filesld6:lengthi1e4:pathl2:..4:evileee4:name8:test.dir12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
        expect_err(&wrap_info(traversal_files), "path segment");
        let traversal_name =
            b"d6:lengthi1e4:name7:../evil12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
        expect_err(&wrap_info(traversal_name), "name");
        let missing_path = b"d5:filesld6:lengthi1eee4:name4:test12:piece lengthi16384e6:pieces20:0123456789abcdefghije";
        expect_err(&wrap_info(missing_path), "missing path");
        let v2_int_pieces = b"d6:lengthi1e12:meta versioni2e4:name4:test6:piecesi0ee";
        expect_err(&wrap_info(v2_int_pieces), "byte-string");
        let bad_pieces_len =
            b"d6:lengthi1e4:name4:test12:piece lengthi16384e6:pieces19:0123456789abcdefghie";
        expect_err(&wrap_info(bad_pieces_len), "multiple of 20");
        let bad_version = b"d6:lengthi1e12:meta versioni3e4:name4:teste";
        expect_err(&wrap_info(bad_version), "meta version");
    }

    #[test]
    fn rejects_dual_name_windows_components_and_reserved_names() {
        fn single_name_info(name: &[u8]) -> Vec<u8> {
            let mut info = b"d6:lengthi1e4:name".to_vec();
            info.extend_from_slice(format!("{}:", name.len()).as_bytes());
            info.extend_from_slice(name);
            info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:0123456789abcdefghij");
            info.push(b'e');
            info
        }
        fn path_info(segment: &[u8]) -> Vec<u8> {
            let mut info = b"d5:filesld6:lengthi1e4:pathl".to_vec();
            info.extend_from_slice(format!("{}:", segment.len()).as_bytes());
            info.extend_from_slice(segment);
            info.extend_from_slice(
                b"eee4:name4:test12:piece lengthi16384e6:pieces20:0123456789abcdefghije",
            );
            info
        }

        let evil_fallback = b"d6:lengthi1e4:name7:../evil10:name.utf-89:preferrede";
        expect_err(&wrap_info(evil_fallback), "name");
        let evil_utf8 = b"d6:lengthi1e4:name4:good10:name.utf-87:../evile";
        expect_err(&wrap_info(evil_utf8), "name");
        let bad_utf8 = b"d6:lengthi1e4:name4:good10:name.utf-82:\xff\xfee";
        expect_err(&wrap_info(bad_utf8), "not valid UTF-8");
        let empty_utf8 = b"d6:lengthi1e4:name4:good10:name.utf-80:e";
        expect_err(&wrap_info(empty_utf8), "must not be empty");
        let mut oversized_utf8 = b"d6:lengthi1e4:name4:good10:name.utf-8".to_vec();
        let big = vec![b'a'; 4097];
        oversized_utf8.extend_from_slice(format!("{}:", big.len()).as_bytes());
        oversized_utf8.extend_from_slice(&big);
        oversized_utf8.push(b'e');
        expect_err(&wrap_info(&oversized_utf8), "exceeds 4096 bytes");

        for bad in [
            b"foo.".as_slice(),
            b"foo ",
            b".. ",
            b"CON",
            b"con.txt",
            b"PRN.log",
            b"AUX",
            b"NUL",
            b"COM1",
            b"com9.tar",
            b"LPT1",
            b"lpt9.x",
            b"C:",
            b"foo:bar",
        ] {
            expect_err(&wrap_info(&single_name_info(bad)), "torrent name");
        }
        for bad in [
            b"foo.".as_slice(),
            b"foo ",
            b".. ",
            b"CON",
            b"con.txt",
            b"PRN",
            b"AUX.log",
            b"NUL",
            b"COM1",
            b"lpt9.tar",
            b"a:b",
            b"C:",
        ] {
            expect_err(&wrap_info(&path_info(bad)), "path segment");
        }
        for good in [b"COM0".as_slice(), b"console", b"movie.2024", b"a.b"] {
            parse_torrent(&wrap_info(&single_name_info(good))).expect("safe name accepted");
        }
        for good in [b"COM0".as_slice(), b"console", b"a.txt", b"sub"] {
            parse_torrent(&wrap_info(&path_info(good))).expect("safe segment accepted");
        }
    }

    #[test]
    fn rejects_empty_pieces_for_v1_v2_and_hybrid() {
        let v1 = b"d6:lengthi1e4:name4:test12:piece lengthi16384e6:pieces0:e";
        expect_err(&wrap_info(v1), "pieces must not be empty");
        let v2 = b"d6:lengthi1e12:meta versioni2e4:name4:test6:pieces0:e";
        expect_err(&wrap_info(v2), "pieces must not be empty");
        let hybrid = b"d6:lengthi1e12:meta versioni2e4:name4:test12:piece lengthi16384e6:pieces0:e";
        expect_err(&wrap_info(hybrid), "pieces must not be empty");
    }

    #[test]
    fn v2_only_torrent_hashes_sha256_without_pieces() {
        let meta = parse_torrent(&wrap_info(V2_INFO)).expect("v2-only torrent parses");
        assert_eq!(meta.info_hash.len(), 64);
        assert_eq!(
            meta.info_hash,
            "c69a57ac264e88d2f26cf0475ea554d8cfb1decdc24c07b2ab73f1629659e316"
        );
        assert_eq!(meta.info_hash_v2.as_deref(), Some(meta.info_hash.as_str()));
        assert_eq!(
            hex_lower(Sha256::digest(V2_INFO).as_slice()),
            meta.info_hash
        );
        assert_eq!(meta.name, "v2.file");
        assert_eq!(meta.size_bytes, 2048);
    }

    #[test]
    fn meta_version_two_with_pieces_uses_v1_sha1() {
        let meta = parse_torrent(&wrap_info(HYBRID_INFO)).expect("hybrid torrent parses");
        assert_eq!(meta.info_hash.len(), 40);
        let expected_v2 = hex_lower(Sha256::digest(HYBRID_INFO).as_slice());
        assert_eq!(meta.info_hash, "f637720d245dd3b836f9bb3f8c90c102d3805d10");
        assert_eq!(meta.info_hash_v2.as_deref(), Some(expected_v2.as_str()));
        assert_eq!(
            expected_v2,
            "15d50f3956afe9ac653a1cbd2ce60327a0bfb6fb0c7ddbbde9fdbd5a336dbf57"
        );
        assert_eq!(meta.name, "v2.file");
        assert_eq!(
            meta.size_bytes, 2048,
            "hybrid size is authoritative from v1"
        );
    }

    #[test]
    fn v2_only_multi_file_tree_sums_nested_lengths() {
        // 故意把 sub 放在 a.bin 前面：file tree 的键不要求字典序。
        let tree = bencode_dict(&[
            (
                b"sub".as_slice(),
                bencode_dict(&[(
                    b"b.bin".as_slice(),
                    file_tree_leaf(2048, Some(PIECES_ROOT_32)),
                )]),
            ),
            (
                b"a.bin".as_slice(),
                file_tree_leaf(1024, Some(PIECES_ROOT_32)),
            ),
        ]);
        let info = v2_only_info(tree);
        let meta = parse_torrent(&wrap_info(&info)).expect("multi-file v2-only parses");
        assert_eq!(meta.info_hash.len(), 64);
        assert_eq!(meta.info_hash, hex_lower(Sha256::digest(&info).as_slice()));
        assert_eq!(meta.info_hash_v2.as_deref(), Some(meta.info_hash.as_str()));
        assert_eq!(meta.name, "test");
        assert_eq!(meta.size_bytes, 3072);
    }

    #[test]
    fn v2_only_zero_length_file_pieces_root_is_optional_but_validated() {
        let without_root = v2_only_torrent(bencode_dict(&[(
            b"empty.bin".as_slice(),
            file_tree_leaf(0, None),
        )]));
        let meta = parse_torrent(&without_root).expect("zero-length file without pieces root");
        assert_eq!(meta.size_bytes, 0);
        assert_eq!(meta.info_hash.len(), 64);

        let with_root = v2_only_torrent(bencode_dict(&[(
            b"empty.bin".as_slice(),
            file_tree_leaf(0, Some(PIECES_ROOT_32)),
        )]));
        let meta = parse_torrent(&with_root).expect("zero-length file with pieces root");
        assert_eq!(meta.size_bytes, 0);

        for bad_root in [&b"short"[..], &b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"[..]] {
            let bad = v2_only_torrent(bencode_dict(&[(
                b"empty.bin".as_slice(),
                file_tree_leaf(0, Some(bad_root)),
            )]));
            expect_err(&bad, "pieces root");
        }
    }

    #[test]
    fn v2_only_nonempty_file_requires_32_byte_pieces_root() {
        let missing = v2_only_torrent(bencode_dict(&[(
            b"a.bin".as_slice(),
            file_tree_leaf(1024, None),
        )]));
        expect_err(&missing, "pieces root");
        for bad_root in [&b"short"[..], &b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"[..]] {
            let bad = v2_only_torrent(bencode_dict(&[(
                b"a.bin".as_slice(),
                file_tree_leaf(1024, Some(bad_root)),
            )]));
            expect_err(&bad, "pieces root");
        }
        let wrong_type = file_tree_leaf_with_attributes(&[
            (b"length".as_slice(), bencode_int(1024)),
            (b"pieces root".as_slice(), bencode_int(32)),
        ]);
        let bad = v2_only_torrent(bencode_dict(&[(b"a.bin".as_slice(), wrong_type)]));
        expect_err(&bad, "pieces root");
    }

    #[test]
    fn v2_only_rejects_missing_file_tree() {
        let fake_v2 = bencode_dict(&[
            (b"length".as_slice(), bencode_int(1)),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
        ]);
        expect_err(&wrap_info(&fake_v2), "file tree");

        let fake_v2_without_length = bencode_dict(&[
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
        ]);
        expect_err(&wrap_info(&fake_v2_without_length), "file tree");
    }

    #[test]
    fn hybrid_rejects_missing_file_tree() {
        let fake_hybrid = bencode_dict(&[
            (b"length".as_slice(), bencode_int(1)),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
            (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
        ]);
        expect_err(&wrap_info(&fake_hybrid), "file tree");
    }

    #[test]
    fn v2_rejects_missing_or_invalid_piece_length() {
        let tree = || bencode_dict(&[(b"a.bin".as_slice(), file_tree_leaf(0, None))]);
        for (label, piece_length) in [
            ("missing", None),
            ("zero", Some(0_i64)),
            ("negative", Some(-16_384)),
            ("too small", Some(8_192)),
            ("not power of two", Some(24_576)),
            ("three times a power", Some(49_152)),
        ] {
            let mut entries: Vec<(&[u8], Vec<u8>)> = vec![
                (b"file tree".as_slice(), tree()),
                (b"meta version".as_slice(), bencode_int(2)),
                (b"name".as_slice(), bencode_bytes(b"test")),
            ];
            if let Some(length) = piece_length {
                entries.push((b"piece length".as_slice(), bencode_int(length)));
            }
            let info = bencode_dict(&entries);
            let error = parse_torrent(&wrap_info(&info))
                .expect_err("invalid v2 piece length must be rejected");
            assert!(
                error.contains("piece length"),
                "{label}: unexpected error {error:?}"
            );
        }
        let non_integer = bencode_dict(&[
            (b"file tree".as_slice(), tree()),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_bytes(b"16384")),
        ]);
        expect_err(&wrap_info(&non_integer), "piece length");

        for valid in [16_384_i64, 32_768, 262_144] {
            let info = bencode_dict(&[
                (b"file tree".as_slice(), tree()),
                (b"meta version".as_slice(), bencode_int(2)),
                (b"name".as_slice(), bencode_bytes(b"test")),
                (b"piece length".as_slice(), bencode_int(valid)),
            ]);
            parse_torrent(&wrap_info(&info)).expect("valid v2 piece length accepted");
        }
    }

    #[test]
    fn v2_only_rejects_v1_length_and_files_fields() {
        let tree = || bencode_dict(&[(b"a.bin".as_slice(), file_tree_leaf(0, None))]);
        let with_length = bencode_dict(&[
            (b"file tree".as_slice(), tree()),
            (b"length".as_slice(), bencode_int(0)),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
        ]);
        expect_err(&wrap_info(&with_length), "must not contain length or files");
        let with_files = bencode_dict(&[
            (b"file tree".as_slice(), tree()),
            (b"files".as_slice(), b"ld6:lengthi1e4:pathl1:aeee".to_vec()),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
        ]);
        expect_err(&wrap_info(&with_files), "must not contain length or files");
    }

    #[test]
    fn hybrid_requires_exactly_one_v1_size_field() {
        let tree = || {
            bencode_dict(&[(
                b"a.bin".as_slice(),
                file_tree_leaf(1024, Some(PIECES_ROOT_32)),
            )])
        };
        let hybrid = |size: &[(&[u8], Vec<u8>)]| {
            let mut entries: Vec<(&[u8], Vec<u8>)> = vec![
                (b"file tree".as_slice(), tree()),
                (b"meta version".as_slice(), bencode_int(2)),
                (b"name".as_slice(), bencode_bytes(b"test")),
                (b"piece length".as_slice(), bencode_int(16_384)),
                (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
            ];
            entries.extend_from_slice(size);
            bencode_dict(&entries)
        };
        expect_err(&wrap_info(&hybrid(&[])), "neither length nor files");
        expect_err(
            &wrap_info(&hybrid(&[
                (b"length".as_slice(), bencode_int(1024)),
                (b"files".as_slice(), b"ld6:lengthi1e4:pathl1:aeee".to_vec()),
            ])),
            "both length and files",
        );

        let valid = hybrid(&[(b"length".as_slice(), bencode_int(1024))]);
        let meta = parse_torrent(&wrap_info(&valid)).expect("single-file hybrid parses");
        assert_eq!(meta.info_hash.len(), 40);
        assert_eq!(meta.info_hash_v2.as_deref().map(str::len), Some(64));
        assert_eq!(meta.size_bytes, 1024);
    }

    #[test]
    fn v1_rejects_file_tree_and_other_meta_versions() {
        let tree = || bencode_dict(&[(b"a.bin".as_slice(), file_tree_leaf(0, None))]);
        let v1_with_tree = bencode_dict(&[
            (b"file tree".as_slice(), tree()),
            (b"length".as_slice(), bencode_int(0)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
            (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
        ]);
        expect_err(&wrap_info(&v1_with_tree), "file tree");

        let explicit_v1_with_tree = bencode_dict(&[
            (b"file tree".as_slice(), tree()),
            (b"length".as_slice(), bencode_int(0)),
            (b"meta version".as_slice(), bencode_int(1)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
            (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
        ]);
        expect_err(&wrap_info(&explicit_v1_with_tree), "file tree");

        let missing_pieces = bencode_dict(&[
            (b"length".as_slice(), bencode_int(0)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
        ]);
        expect_err(&wrap_info(&missing_pieces), "missing pieces");

        for version in [0_i64, 3, -1] {
            let info = bencode_dict(&[
                (b"length".as_slice(), bencode_int(0)),
                (b"meta version".as_slice(), bencode_int(version)),
                (b"name".as_slice(), bencode_bytes(b"test")),
                (b"piece length".as_slice(), bencode_int(16_384)),
                (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
            ]);
            expect_err(&wrap_info(&info), "unsupported torrent meta version");
        }
    }

    #[test]
    fn rejects_file_tree_root_file_and_empty_nodes() {
        expect_err(&v2_only_torrent(file_tree_leaf(0, None)), "file tree root");
        expect_err(&v2_only_torrent(b"le".to_vec()), "file tree node");
        expect_err(&v2_only_torrent(bencode_dict(&[])), "file tree");

        let empty_child = bencode_dict(&[(b"empty".as_slice(), bencode_dict(&[]))]);
        expect_err(&v2_only_torrent(empty_child), "empty directory");

        let nested_empty = bencode_dict(&[(
            b"outer".as_slice(),
            bencode_dict(&[(b"inner".as_slice(), bencode_dict(&[]))]),
        )]);
        expect_err(&v2_only_torrent(nested_empty), "empty directory");

        let file_and_child = bencode_dict(&[
            (
                b"".as_slice(),
                bencode_dict(&[(b"length".as_slice(), bencode_int(0))]),
            ),
            (b"child".as_slice(), file_tree_leaf(0, None)),
        ]);
        expect_err(
            &v2_only_torrent(bencode_dict(&[(b"mixed".as_slice(), file_and_child)])),
            "both a file and directories",
        );

        let child_and_file = bencode_dict(&[
            (b"child".as_slice(), file_tree_leaf(0, None)),
            (
                b"".as_slice(),
                bencode_dict(&[(b"length".as_slice(), bencode_int(0))]),
            ),
        ]);
        expect_err(
            &v2_only_torrent(bencode_dict(&[(b"mixed".as_slice(), child_and_file)])),
            "both a file and directories",
        );

        let leaf = file_tree_leaf(0, None);
        let mut duplicate = b"d".to_vec();
        duplicate.extend_from_slice(&bencode_bytes(b"a"));
        duplicate.extend_from_slice(&leaf);
        duplicate.extend_from_slice(&bencode_bytes(b"a"));
        duplicate.extend_from_slice(&leaf);
        duplicate.push(b'e');
        expect_err(
            &v2_only_torrent(duplicate),
            "duplicate bencode dictionary key",
        );
    }

    #[test]
    fn rejects_unsafe_file_tree_segments() {
        for bad in [
            b"..".as_slice(),
            b"foo/bar",
            b"foo\\bar",
            b"foo:bar",
            b"CON",
            b"con.txt",
            b"foo.",
            b"foo ",
            b"\xff\xfe",
            b"a\0b",
            b"a\nb",
        ] {
            let tree = bencode_dict(&[(bad, file_tree_leaf(0, None))]);
            let error = parse_torrent(&v2_only_torrent(tree)).expect_err("unsafe segment rejected");
            assert!(
                error.contains("path segment"),
                "bad segment {bad:?}: unexpected error {error:?}"
            );
        }
    }

    #[test]
    fn enforces_file_tree_depth_limit() {
        fn nested_tree(directories: usize) -> Vec<u8> {
            let mut node = file_tree_leaf(0, None);
            for _ in 0..directories {
                node = bencode_dict(&[(b"d".as_slice(), node)]);
            }
            node
        }
        // 根字典=3 层，每包一层目录 +1，叶子属性字典再 +1。
        // 60 层目录时属性字典为第 64 层，61 层目录时为第 65 层。
        let accepted = v2_only_torrent(nested_tree(MAX_BENCODE_DEPTH - 4));
        let meta = parse_torrent(&accepted).expect("64 nesting levels accepted");
        assert_eq!(meta.size_bytes, 0);
        let rejected = v2_only_torrent(nested_tree(MAX_BENCODE_DEPTH - 3));
        expect_err(&rejected, "nesting exceeds 64 levels");
    }

    #[test]
    fn rejects_file_tree_over_the_file_limit() {
        let leaf = file_tree_leaf(0, None);
        let mut tree = Vec::with_capacity(MAX_TORRENT_FILES * 24);
        tree.push(b'd');
        for index in 0..=MAX_TORRENT_FILES {
            let key = format!("{index:x}");
            tree.extend_from_slice(&bencode_bytes(key.as_bytes()));
            tree.extend_from_slice(&leaf);
        }
        tree.push(b'e');
        let torrent = v2_only_torrent(tree);
        assert!(
            torrent.len() < MAX_BENCODE_BYTES,
            "fixture must fit the bencode input limit"
        );
        expect_err(&torrent, "too many files");
    }

    #[test]
    fn rejects_file_tree_length_overflow_negative_and_missing() {
        // 两个 i64::MAX 仍在 u64 范围内，三个才溢出。
        let tree = bencode_dict(&[
            (
                b"a".as_slice(),
                file_tree_leaf(i64::MAX, Some(PIECES_ROOT_32)),
            ),
            (
                b"b".as_slice(),
                file_tree_leaf(i64::MAX, Some(PIECES_ROOT_32)),
            ),
            (
                b"c".as_slice(),
                file_tree_leaf(i64::MAX, Some(PIECES_ROOT_32)),
            ),
        ]);
        expect_err(&v2_only_torrent(tree), "size overflows u64");

        let negative = v2_only_torrent(bencode_dict(&[(
            b"a".as_slice(),
            file_tree_leaf(-1, Some(PIECES_ROOT_32)),
        )]));
        expect_err(&negative, "must not be negative");

        let missing = v2_only_torrent(bencode_dict(&[(
            b"a".as_slice(),
            file_tree_leaf_with_attributes(&[]),
        )]));
        expect_err(&missing, "missing length");

        let non_integer =
            file_tree_leaf_with_attributes(&[(b"length".as_slice(), bencode_bytes(b"1"))]);
        let non_integer = v2_only_torrent(bencode_dict(&[(b"a".as_slice(), non_integer)]));
        expect_err(&non_integer, "length must be an integer");
    }

    #[test]
    fn file_tree_unknown_attributes_are_validated_as_bencode() {
        let valid = file_tree_leaf_with_attributes(&[
            (b"length".as_slice(), bencode_int(0)),
            (b"sha1".as_slice(), bencode_bytes(&[0x11; 20])),
            (
                b"extra".as_slice(),
                bencode_dict(&[(b"nested".as_slice(), bencode_int(7))]),
            ),
        ]);
        let meta = parse_torrent(&v2_only_torrent(bencode_dict(&[(
            b"a.bin".as_slice(),
            valid,
        )])))
        .expect("unknown attributes parse");
        assert_eq!(meta.size_bytes, 0);

        let invalid = file_tree_leaf_with_attributes(&[
            (b"length".as_slice(), bencode_int(0)),
            (b"extra".as_slice(), b"i01e".to_vec()),
        ]);
        let error = parse_torrent(&v2_only_torrent(bencode_dict(&[(
            b"a.bin".as_slice(),
            invalid,
        )])))
        .expect_err("invalid extension bencode rejected");
        assert!(
            error.contains("leading zeros"),
            "unexpected error {error:?}"
        );
    }

    #[test]
    fn v1_files_validate_path_and_path_utf8_symmetrically() {
        let info = v1_files_info(&[v1_file_entry(
            10,
            None,
            Some(&path_list(&[b"dir", b"safe.bin"])),
        )]);
        let meta = parse_torrent(&wrap_info(&info)).expect("path.utf-8-only accepted");
        assert_eq!(meta.size_bytes, 10);

        let info = v1_files_info(&[v1_file_entry(
            10,
            Some(&path_list(&[b"dir", b"safe.bin"])),
            Some(&path_list(&[b"dir", b"preferred.bin"])),
        )]);
        let meta = parse_torrent(&wrap_info(&info)).expect("both safe paths accepted");
        assert_eq!(meta.size_bytes, 10);

        let info = v1_files_info(&[v1_file_entry(
            10,
            Some(&path_list(&[b"..", b"evil"])),
            Some(&path_list(&[b"safe.bin"])),
        )]);
        expect_err(&wrap_info(&info), "path segment");

        let info = v1_files_info(&[v1_file_entry(
            10,
            Some(&path_list(&[b"safe.bin"])),
            Some(&path_list(&[b"..", b"evil"])),
        )]);
        expect_err(&wrap_info(&info), "path segment");

        let info = v1_files_info(&[v1_file_entry(10, None, Some(&path_list(&[b"CON"])))]);
        expect_err(&wrap_info(&info), "reserved Windows device name");

        let info = v1_files_info(&[v1_file_entry(10, None, None)]);
        expect_err(&wrap_info(&info), "missing path");
    }

    #[test]
    fn rejects_structurally_invalid_torrents() {
        let cases: [(&str, &[u8]); 7] = [
            ("empty", b""),
            ("integer top level", b"i0e"),
            ("list top level", b"le"),
            ("truncated dictionary", b"d4:info"),
            ("missing info", b"de"),
            ("info not a dictionary", b"d4:infoi1ee"),
            ("non-string key", b"di1ei0ee"),
        ];
        for (label, bytes) in cases {
            assert!(parse_torrent(bytes).is_err(), "expected rejection: {label}");
        }
        let mut trailing = single_file_torrent();
        trailing.push(b'x');
        expect_err(&trailing, "trailing bytes");
        expect_err(b"d4:infod6:lengthi1e4:name1:x", "bencode");
    }

    #[test]
    fn rejects_malformed_integers() {
        let cases: [(&str, &[u8], &str); 7] = [
            (
                "leading zero",
                b"d4:infod6:lengthi01e4:name1:xee",
                "leading zeros",
            ),
            (
                "negative zero",
                b"d4:infod6:lengthi-0e4:name1:xee",
                "negative zero",
            ),
            (
                "negative length",
                b"d4:infod6:lengthi-5e4:name1:xee",
                "must not be negative",
            ),
            ("plus sign", b"d4:infod6:lengthi+5e4:name1:xee", "non-digit"),
            (
                "empty integer",
                b"d4:infod6:lengthie4:name1:xee",
                "empty bencode integer",
            ),
            (
                "i64 overflow",
                b"d4:infod6:lengthi9223372036854775808e4:name1:xee",
                "overflows",
            ),
            (
                "non-digit",
                b"d4:infod6:lengthi5x5e4:name1:xee",
                "non-digit",
            ),
        ];
        for (label, bytes, needle) in cases {
            let error = parse_torrent(bytes).expect_err("malformed integer must be rejected");
            assert!(
                error.contains(needle),
                "{label}: expected {needle:?}, got {error:?}"
            );
        }
        expect_err(b"d4:infod6:lengthi5", "unterminated bencode integer");
    }

    #[test]
    fn rejects_duplicate_keys_but_accepts_unsorted_keys() {
        let mut duplicate = b"d4:info".to_vec();
        duplicate.extend_from_slice(SINGLE_INFO);
        duplicate.extend_from_slice(b"4:info");
        duplicate.extend_from_slice(SINGLE_INFO);
        duplicate.push(b'e');
        expect_err(&duplicate, "duplicate bencode dictionary key");
        expect_err(
            b"d4:infod6:lengthi1e6:lengthi2e4:name1:xee",
            "duplicate bencode dictionary key",
        );

        // 顶层键按 info、announce 的乱序排列仍可解析。
        let mut unsorted_top = b"d4:info".to_vec();
        unsorted_top.extend_from_slice(SINGLE_INFO);
        unsorted_top.extend_from_slice(b"8:announce30:http://tracker.example.com/ann");
        unsorted_top.push(b'e');
        let meta = parse_torrent(&unsorted_top).expect("unsorted top-level keys parse");
        assert_eq!(meta.info_hash, SINGLE_SHA1);
    }

    #[test]
    fn enforces_max_nesting_depth() {
        fn nested_torrent(lists: usize) -> Vec<u8> {
            let mut bytes = b"d4:deep".to_vec();
            bytes.extend(std::iter::repeat_n(b'l', lists));
            bytes.extend_from_slice(b"i0e");
            bytes.extend(std::iter::repeat_n(b'e', lists));
            bytes.extend_from_slice(
                b"4:infod6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces20:0123456789abcdefghijee",
            );
            bytes
        }
        // 顶层字典计第 1 层：1 + 63 = 64 层可接受，1 + 64 = 65 层拒绝。
        let accepted = parse_torrent(&nested_torrent(MAX_BENCODE_DEPTH - 1))
            .expect("64 nesting levels are accepted");
        assert_eq!(accepted.size_bytes, 1);
        expect_err(
            &nested_torrent(MAX_BENCODE_DEPTH),
            "nesting exceeds 64 levels",
        );
        expect_err(
            &nested_torrent(MAX_BENCODE_DEPTH + 1),
            "nesting exceeds 64 levels",
        );
    }

    #[test]
    fn rejects_input_over_the_size_limit() {
        let mut oversized = single_file_torrent();
        oversized.resize(MAX_BENCODE_BYTES + 1, b' ');
        expect_err(
            &oversized,
            &format!("torrent exceeds {MAX_BENCODE_BYTES} bytes"),
        );
    }

    #[test]
    fn rejects_invalid_empty_missing_or_oversized_names() {
        let cases: [(&str, &[u8], &str); 4] = [
            (
                "invalid utf-8",
                b"d6:lengthi1e4:name2:\xff\xfee",
                "not valid UTF-8",
            ),
            ("empty name", b"d6:lengthi1e4:name0:e", "must not be empty"),
            ("missing name", b"d6:lengthi1ee", "missing name"),
            (
                "non-string name",
                b"d6:lengthi1e4:namei5ee",
                "bencode byte-string length",
            ),
        ];
        for (label, info, needle) in cases {
            let error = parse_torrent(&wrap_info(info)).expect_err("bad name must be rejected");
            assert!(
                error.contains(needle),
                "{label}: expected {needle:?}, got {error:?}"
            );
        }
        let mut long_name = b"d6:lengthi1e4:name4097:".to_vec();
        long_name.extend(std::iter::repeat_n(b'a', 4097));
        long_name.push(b'e');
        expect_err(&wrap_info(&long_name), "exceeds 4096 bytes");
    }

    #[test]
    fn validates_files_list_and_length_semantics() {
        expect_err(
            &wrap_info(
                b"d5:filesle4:name1:x12:piece lengthi16384e6:pieces20:0123456789abcdefghije",
            ),
            "torrent files list must not be empty",
        );

        let cases: [(&str, &[u8], &str); 6] = [
            (
                "neither length nor files",
                b"d4:name1:xe",
                "neither length nor files",
            ),
            (
                "both length and files",
                b"d6:lengthi1e5:filesld6:lengthi1e4:pathl1:aeee4:name1:xe",
                "both length and files",
            ),
            (
                "files not a list",
                b"d5:filesi1e4:name1:xe",
                "files must be a list",
            ),
            (
                "entry not a dictionary",
                b"d5:filesli1ee4:name1:xe",
                "file entry must be a dictionary",
            ),
            (
                "entry missing length",
                b"d5:filesld4:pathl1:aeee4:name1:xe",
                "missing length",
            ),
            (
                "negative entry length",
                b"d5:filesld6:lengthi-1e4:pathl1:aeee4:name1:xe",
                "must not be negative",
            ),
        ];
        for (label, info, needle) in cases {
            let error =
                parse_torrent(&wrap_info(info)).expect_err("invalid files list must be rejected");
            assert!(
                error.contains(needle),
                "{label}: expected {needle:?}, got {error:?}"
            );
        }

        let overflow = b"d5:filesld6:lengthi9223372036854775807e4:pathl1:aeed6:lengthi9223372036854775807e4:pathl1:aeed6:lengthi9223372036854775807e4:pathl1:aeee4:name1:xe";
        expect_err(&wrap_info(overflow), "size overflows u64");
    }

    #[test]
    fn hybrid_rejects_empty_files_list_instead_of_forging_zero_size() {
        let tree = bencode_dict(&[(
            b"movie.bin".as_slice(),
            file_tree_leaf(1024, Some(PIECES_ROOT_32)),
        )]);
        let info = bencode_dict(&[
            (b"file tree".as_slice(), tree),
            (b"files".as_slice(), b"le".to_vec()),
            (b"meta version".as_slice(), bencode_int(2)),
            (b"name".as_slice(), bencode_bytes(b"test")),
            (b"piece length".as_slice(), bencode_int(16_384)),
            (b"pieces".as_slice(), bencode_bytes(PIECES_20)),
        ]);
        expect_err(&wrap_info(&info), "torrent files list must not be empty");
    }

    #[test]
    fn rejects_malformed_byte_string_lengths() {
        let cases: [(&str, &[u8], &str); 6] = [
            ("leading zero length", b"d04:infodee", "leading zeros"),
            ("truncated string", b"d4:info5:abce", "truncated"),
            (
                "negative length prefix",
                b"d-1:ae",
                "invalid bencode byte-string length",
            ),
            (
                "missing colon",
                b"d4info0:e",
                "invalid bencode byte-string length",
            ),
            (
                "huge length",
                b"d99999999999999999999999999:ae",
                "overflows",
            ),
            (
                "empty length",
                b"d:ae",
                "invalid bencode byte-string length",
            ),
        ];
        for (label, bytes, needle) in cases {
            let error = parse_torrent(bytes).expect_err("malformed byte string must be rejected");
            assert!(
                error.contains(needle),
                "{label}: expected {needle:?}, got {error:?}"
            );
        }
    }

    #[test]
    fn magnet_accepts_40_hex_btih_in_any_case() {
        let lower = format!("magnet:?xt=urn:btih:{HASH_HEX}");
        assert_eq!(parse_magnet_infohash(&lower).as_deref(), Some(HASH_HEX));
        let upper = format!("magnet:?xt=URN:BTIH:{}", HASH_HEX.to_ascii_uppercase());
        assert_eq!(parse_magnet_infohash(&upper).as_deref(), Some(HASH_HEX));
        let padded = format!("  MAGNET:?xt=urn:btih:{}  ", HASH_HEX.to_ascii_uppercase());
        assert_eq!(parse_magnet_infohash(&padded).as_deref(), Some(HASH_HEX));
    }

    #[test]
    fn magnet_decodes_32_char_base32_btih() {
        let upper = format!("magnet:?xt=urn:btih:{HASH_BASE32}");
        assert_eq!(parse_magnet_infohash(&upper).as_deref(), Some(HASH_HEX));
        let lower = format!("magnet:?xt=urn:btih:{}", HASH_BASE32.to_ascii_lowercase());
        assert_eq!(parse_magnet_infohash(&lower).as_deref(), Some(HASH_HEX));
        assert_eq!(HASH_BASE32.len(), 32);
    }

    #[test]
    fn magnet_percent_decodes_and_scans_every_xt() {
        let uri = format!(
            "magnet:?dn=release&xt=urn:btih:short&xt=urn%3Abtih%3A{HASH_HEX}&xt=urn:btih:{OTHER_HEX}"
        );
        assert_eq!(parse_magnet_infohash(&uri).as_deref(), Some(HASH_HEX));
        assert_eq!(
            parse_magnet_infohashes(&uri),
            vec![HASH_HEX.to_owned(), OTHER_HEX.to_owned()]
        );
        let upper_key = format!("magnet:?XT=urn:btih:{OTHER_HEX}");
        assert_eq!(
            parse_magnet_infohash(&upper_key).as_deref(),
            Some(OTHER_HEX)
        );
        let first_wins = format!("magnet:?xt=urn:btih:{OTHER_HEX}&xt=urn:btih:{HASH_HEX}");
        assert_eq!(
            parse_magnet_infohash(&first_wins).as_deref(),
            Some(OTHER_HEX)
        );
    }

    #[test]
    fn magnet_checked_rejects_multiple_distinct_btih_or_btmh() {
        let two_btih = format!("magnet:?xt=urn:btih:{HASH_HEX}&xt=urn:btih:{OTHER_HEX}");
        assert_eq!(
            parse_magnet_infohashes_checked(&two_btih).expect_err("two btih"),
            "磁力链包含多个冲突的 info hash"
        );
        let v2_a = "cd".repeat(32);
        let v2_b = "ef".repeat(32);
        let two_btmh = format!("magnet:?xt=urn:btmh:{v2_a}&xt=urn:btmh:{v2_b}");
        assert_eq!(
            parse_magnet_infohashes_checked(&two_btmh).expect_err("two btmh"),
            "磁力链包含多个冲突的 info hash"
        );
        let duplicate_btih = format!(
            "magnet:?xt=urn:btih:{HASH_HEX}&xt=urn:btih:{}",
            HASH_HEX.to_ascii_uppercase()
        );
        assert_eq!(
            parse_magnet_infohashes_checked(&duplicate_btih).expect("same btih dedup"),
            vec![HASH_HEX.to_owned()]
        );
        let hybrid = format!("magnet:?xt=urn:btih:{HASH_HEX}&xt=urn:btmh:{v2_a}");
        assert_eq!(
            parse_magnet_infohashes_checked(&hybrid).expect("one btih + one btmh"),
            vec![HASH_HEX.to_owned(), v2_a]
        );
    }

    #[test]
    fn magnet_rejects_bad_btih_values_and_non_magnet_uris() {
        let invalid_xts = [
            format!("urn:btih:{}", &HASH_HEX[..39]),
            format!("urn:btih:{HASH_HEX}0"),
            format!("urn:btih:{}", "g".repeat(40)),
            format!("urn:btih:{}", &HASH_BASE32[..31]),
            format!("urn:btih:{HASH_BASE32}A"),
            format!("urn:btih:{}", "0".repeat(32)),
            format!("urn:btih:{HASH_HEX} "),
            format!("urn:sha1:{HASH_HEX}"),
            "urn:btih:".to_owned(),
        ];
        for xt in invalid_xts {
            // 追加参数，避免尾随空格被 URL 解析器的首尾裁剪吞掉。
            let uri = format!("magnet:?xt={xt}&dn=after");
            assert!(
                parse_magnet_infohash(&uri).is_none(),
                "expected rejection: {xt:?}"
            );
        }
        assert!(parse_magnet_infohash("").is_none());
        assert!(parse_magnet_infohash("magnet:").is_none());
        assert!(parse_magnet_infohash("magnet:?dn=name").is_none());
        assert!(
            parse_magnet_infohash(
                "https://example.com/?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
            )
            .is_none()
        );
        assert!(parse_magnet_infohash("not a uri").is_none());
    }

    #[test]
    fn magnet_supports_btmh_sha256_hashes() {
        let v2 = "ab".repeat(32);
        assert_eq!(
            parse_magnet_infohash(&format!("magnet:?xt=urn:btmh:{v2}")).as_deref(),
            Some(v2.as_str())
        );
        let upper = format!("magnet:?xt=urn:btmh:{}", v2.to_ascii_uppercase());
        assert_eq!(parse_magnet_infohash(&upper).as_deref(), Some(v2.as_str()));
        let prefixed = format!("magnet:?xt=urn:btmh:1220{v2}");
        assert_eq!(
            parse_magnet_infohash(&prefixed).as_deref(),
            Some(v2.as_str())
        );
        for invalid in [
            format!("magnet:?xt=urn:btmh:1221{v2}"),
            format!("magnet:?xt=urn:btmh:{}", &v2[..63]),
            format!("magnet:?xt=urn:btmh:1220{}", &v2[..63]),
            format!("magnet:?xt=urn:btmh:{}", "zz".repeat(32)),
        ] {
            assert!(
                parse_magnet_infohash(&invalid).is_none(),
                "expected rejection: {invalid}"
            );
        }
    }

    #[test]
    fn normalize_info_hash_only_accepts_40_or_64_hex() {
        assert_eq!(normalize_info_hash(HASH_HEX).as_deref(), Some(HASH_HEX));
        assert_eq!(
            normalize_info_hash(&HASH_HEX.to_ascii_uppercase()).as_deref(),
            Some(HASH_HEX)
        );
        let v2 = "ab".repeat(32);
        assert_eq!(
            normalize_info_hash(&v2.to_ascii_uppercase()).as_deref(),
            Some(v2.as_str())
        );
        assert!(is_valid_info_hash(HASH_HEX));
        assert!(is_valid_info_hash(&v2));

        let invalid: [&str; 10] = [
            "",
            "abc",
            &HASH_HEX[..39],
            &format!("{HASH_HEX}0"),
            &"g".repeat(40),
            HASH_BASE32,
            &format!(" {HASH_HEX}"),
            &format!("{HASH_HEX} "),
            &v2[..63],
            &format!("{v2}0"),
        ];
        for raw in invalid {
            assert!(
                normalize_info_hash(raw).is_none(),
                "expected rejection: {raw:?}"
            );
            assert!(!is_valid_info_hash(raw));
        }
    }
}
