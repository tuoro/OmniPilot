//! 脱敏与日志安全辅助函数。

use std::collections::HashMap;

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

/// 判断 JSON 结构空值（`}`/`,`/`]`）之后的字节是否构成空值边界：
/// EOF、ASCII 空白、控制字符或 JSON 结构定界符（`{ } [ ] , :`）。
fn is_json_empty_value_boundary(next: Option<&u8>) -> bool {
    match next {
        None => true,
        Some(&byte) => {
            byte.is_ascii_whitespace()
                || byte.is_ascii_control()
                || matches!(byte, b'{' | b'}' | b'[' | b']' | b',' | b':')
        }
    }
}

/// 扫描非 `[` 开头（或后方完全不存在 `]`）的值，返回替换结束位置。
///
/// 内部 `[`/`]` 配对消费；顶层 `]`/`}`/`,` 仅在其后是末尾、分隔符或控制字符时
/// 视为外层定界符停止，否则作为值内部字符继续消费（如 `api_key=]SECRET`、
/// `api_key=}SECRET` 必须完整脱敏后续明文）。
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
        if byte == b']' || (open_brackets == 0 && matches!(byte, b'}' | b',')) {
            if byte == b']' && open_brackets > 0 {
                open_brackets -= 1;
                value_end += 1;
                continue;
            }
            let mut lookahead = value_end + 1;
            if byte == b']' {
                while bytes.get(lookahead) == Some(&b']') {
                    lookahead += 1;
                }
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

/// 单趟栈式扫描 `[`/`]` 与 `{`/`}`，返回 `open_pos -> close_pos`。
///
/// 两种括号共用同一个栈并按类型配对，感知引号与 `\` 转义。仅当栈非空且引号
/// 前一字节是 `[`、`,`、`:`、`{` 或空白时进入引号模式，避免 `api_key=[a'b]`
/// 这类非 JSON 字符串里的孤立撇号吞掉闭合方括号；`{` 覆盖 JSON 对象首键紧跟
/// 在 `{` 后的合法形态。`reset_quote_on_newline` 用于跨行延展扫描：换行会重置
/// 未闭合引号状态，但括号栈跨行保留以支持 pretty JSON。
fn scan_bracket_matches(
    bytes: &[u8],
    start: usize,
    end: usize,
    reset_quote_on_newline: bool,
) -> HashMap<usize, usize> {
    let mut matches = HashMap::new();
    let mut stack: Vec<(usize, u8)> = Vec::new();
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
            b'[' | b'{' => stack.push((index, byte)),
            b']' | b'}' => {
                let expected_open = if byte == b']' { b'[' } else { b'{' };
                if let Some(&(open, opener)) = stack.last() {
                    if opener == expected_open {
                        stack.pop();
                        matches.insert(open, index);
                    }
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
    // 跨多次 `find_next_secret_key` 调用保留的引号扫描边界：同一行未闭合
    // 引号或已确认的引号跨度在后续匹配替换后仍有效，避免逐次匹配重扫退化。
    let mut scan_state = SecretScanState::default();

    loop {
        let Some((position, matched)) = find_next_secret_key(text, search, &mut scan_state) else {
            output.push_str(&text[cursor..]);
            break;
        };

        let separator_end = position + matched.len;
        let value_start = skip_secret_value_whitespace(bytes, separator_end, &matched);
        let skipped_whitespace = &text[separator_end..value_start];
        let empty_boundary = value_start >= bytes.len()
            || (matched.json_key
                && matches!(bytes[value_start], b'}' | b',' | b']')
                && is_json_empty_value_boundary(bytes.get(value_start + 1)));
        let mut value_end;
        let mut quoted_value = None;
        if empty_boundary {
            // 畸形空值（`}`/`,`/`]`/EOF）：只替换空值本身，绝不吞掉闭合符号。
            value_end = value_start;
        } else if matched.colon && !matched.json_key {
            // 所有 HTTP 冒号头（Authorization、X-Api-Key、Cookie、X-Auth-Token、
            // Proxy-Authorization 等）统一按 RFC 7230 obs-fold 消费续行，顶格新行
            // 立即停止并原样保留；同行分号仍作为值结束边界。
            value_end = header_value_end(bytes, value_start);
        } else if value_start < bytes.len() && matches!(bytes[value_start], b'"' | b'\'') {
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
            // `authorization=...` 等号形态的任意 scheme 凭据同样整段脱敏到
            // 分号/行尾，并支持引号与 obs-fold 续行。
            value_end = header_value_end(bytes, value_start);
        } else if value_start < bytes.len() && matches!(bytes[value_start], b'[' | b'{') {
            // 方括号/花括号包裹的值（如 `api_key=[secret]`、JSON 数组、JSON 对象、
            // 带空格/引号/控制字符的值）：按行单趟配对表 O(1) 查闭合符并整体消费，
            // 避免替换后遗留原始闭合符导致下游 URL 扫描提前终止并泄漏后续参数。
            let is_object = bytes[value_start] == b'{';
            let redacted = omni_core::REDACTED.as_bytes();
            if !is_object && bytes[value_start..].starts_with(redacted) {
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
                    if is_object {
                        if end < bytes.len()
                            && !is_secret_delimiter(bytes[end])
                            && !bytes[end].is_ascii_control()
                        {
                            // 闭合 `}` 后紧跟非定界符活尾巴：从尾巴继续扫描，整体替换
                            // 为单个哨兵，防止尾部凭据泄漏。
                            value_end = scan_plain_value_end(bytes, end);
                        } else {
                            // 保留外层闭合标点（如外层 JSON 对象的 `}`）。
                            value_end = end;
                        }
                    } else {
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
                    }
                } else if matched.json_key {
                    // 明确是 JSON 对象的截断值：未闭合的 `{`/`[` 值按 fail-closed
                    // 整段消费到输入末尾，避免后续行明文泄漏，且只需一次跳跃。
                    value_end = bytes.len();
                } else {
                    // 自由文本中未闭合的 `{`/`[` 值：当前行按既有规则安全扫描，
                    // 后续仅继续消费以水平空白缩进的续行；顶格新行（如 `INFO ok`）
                    // 立即停止并原样保留。
                    let line_end = match unclosed_line_bounds {
                        Some((start, end)) if value_start >= start && value_start < end => end,
                        _ => {
                            let (start, end) = line_bounds(bytes, value_start);
                            unclosed_line_bounds = Some((start, end));
                            end
                        }
                    };
                    let scanned_end = if is_object {
                        line_end
                    } else {
                        scan_unclosed_bracket_value_end(bytes, value_start, line_end)
                    };
                    value_end = if scanned_end >= line_end {
                        unclosed_indented_continuation_end(bytes, line_end)
                    } else {
                        scanned_end
                    };
                }
            }
        } else {
            // 非 `[`/`{` 开头的值也可能内嵌方括号（如 `api_key=abc]SECRET` 或
            // `api_key=prefix[secret]`）：内部 `]` 消费继续；连续 `]` 只有在后面
            // 是末尾/分隔符/控制字符时才作为外层定界符停止并保留。
            value_end = scan_plain_value_end(bytes, value_start);
        }
        if !empty_boundary
            && !(matched.colon && !matched.json_key)
            && !(matched.authorization && !matched.json_key)
            && !matches!(bytes[value_start], b'[' | b'{')
        {
            if let Some(nested) = value_prefix_has_nested_secret_key(bytes, value_start, value_end)
            {
                // 外层敏感键的值内嵌了更内层的敏感键（如
                // `cookiecloud=api_key="SECRET"`、`tokenvalue=token="SECRET"`
                // 或 `cookiecloud="api_key":"SECRET"`）：外层值扫描会在引号/
                // 空白处提前停止并吞掉内层键名，导致内层值失去键前缀而泄漏。
                // 扩展外层值终点覆盖整个内层值，整段替换为单个哨兵，既避免
                // 泄漏也保持幂等；前缀检查只覆盖外层值区间，整体仍为线性。
                value_end = nested.value_end;
            }
        }
        if skipped_whitespace.contains('\r') || skipped_whitespace.contains('\n') {
            // 跨行空白属于 JSON 格式或 HTTP obs-fold 续行，必须原样保留缩进与换行。
            output.push_str(&text[cursor..value_start]);
        } else {
            // 单行水平空白保持历史行为：分隔符后的空白不进入输出。
            output.push_str(&text[cursor..separator_end]);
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
    json_key: bool,
    colon: bool,
    authorization: bool,
}

/// 引号扫描的跨调用缓存边界。
#[derive(Default)]
struct SecretScanState {
    /// 已确认该行再无闭合 `"` 的行尾位置。
    unclosed_quote_line_end: usize,
    /// 已确认内部含 `:`/`=` 的闭合引号跨度终点（闭合引号后一字节）。
    quoted_span_end: usize,
}

/// 判断 `\r\n`/`\n` 之后是否构成 RFC 7230 obs-fold 续行。
///
/// 仅当下一行以水平空白开头且后续存在非空白内容时，返回需要消费的换行与
/// 缩进字节数；顶格新行、空行一律返回 `None`。
fn obs_fold_continuation(bytes: &[u8], newline_start: usize) -> Option<usize> {
    let newline_len = if bytes.get(newline_start) == Some(&b'\n') {
        1
    } else if bytes.get(newline_start) == Some(&b'\r')
        && bytes.get(newline_start + 1) == Some(&b'\n')
    {
        2
    } else {
        return None;
    };
    let mut cursor = newline_start + newline_len;
    if !matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
        return None;
    }
    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    match bytes.get(cursor) {
        None | Some(b'\r' | b'\n') => None,
        Some(_) => Some(cursor - newline_start),
    }
}

/// 返回未闭合 `{`/`[` 值在顶格新行之前的结束位置。
///
/// 从当前行尾开始，只要后续行以水平空白缩进且包含非空白内容就继续消费该
/// 续行；空行/仅空白行会跳过并继续寻找后续缩进续行（fail-closed，避免空行
/// 截断导致后续缩进行泄漏）；遇顶格新行立即停止，换行与后续行原样保留。
fn unclosed_indented_continuation_end(bytes: &[u8], line_end: usize) -> usize {
    let mut end = line_end;
    let mut cursor = line_end;
    loop {
        let newline_len =
            if bytes.get(cursor) == Some(&b'\r') && bytes.get(cursor + 1) == Some(&b'\n') {
                2
            } else if matches!(bytes.get(cursor), Some(b'\r' | b'\n')) {
                1
            } else {
                break;
            };
        let next_line = cursor + newline_len;
        let mut next_end = next_line;
        while next_end < bytes.len() && !matches!(bytes[next_end], b'\r' | b'\n') {
            next_end += 1;
        }
        let line = &bytes[next_line..next_end];
        if line.is_empty() || line.iter().all(|byte| matches!(byte, b' ' | b'\t')) {
            // 空行/仅空白行本身不是续行，但也不能截断其后的缩进续行。
            cursor = next_end;
            continue;
        }
        if matches!(line[0], b' ' | b'\t') {
            end = next_end;
            cursor = next_end;
            continue;
        }
        break;
    }
    end
}

/// 跳过非 JSON 冒号头在 RFC 7230 obs-fold 下的续行缩进。
///
/// 只有 `\r\n`/`\n` 后下一行以 `' '`/`'\t'` 开头才跨行；顶格新行保持原位，
/// 由调用方原样输出，避免把下一个 HTTP 头误当作凭据值。
fn skip_obs_fold_whitespace(bytes: &[u8], mut index: usize) -> usize {
    loop {
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
            index += 1;
        }
        let newline_len = if bytes.get(index) == Some(&b'\n') {
            1
        } else if bytes.get(index) == Some(&b'\r') && bytes.get(index + 1) == Some(&b'\n') {
            2
        } else {
            break;
        };
        let next = index + newline_len;
        if matches!(bytes.get(next), Some(b' ' | b'\t')) {
            index = next;
            continue;
        }
        break;
    }
    index
}

/// 按语法形态跳过分隔符与值之间的空白：
/// - JSON 引号键的冒号后允许任意 ASCII 空白（含换行）；
/// - 非 JSON 冒号头仅跨 RFC 7230 obs-fold 续行（下一行以水平空白开头）；
/// - `=` / `%3d` 等号形态绝不跨行，避免误吞下一行普通日志。
fn skip_secret_value_whitespace(
    bytes: &[u8],
    separator_end: usize,
    matched: &SecretMatch,
) -> usize {
    if matched.colon && matched.json_key {
        let mut index = separator_end;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\r' | b'\n') {
            index += 1;
        }
        index
    } else if matched.colon {
        skip_obs_fold_whitespace(bytes, separator_end)
    } else {
        let mut index = separator_end;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
            index += 1;
        }
        index
    }
}

/// 扫描冒号头/`authorization=` 值的结束位置。
///
/// 整段凭据值脱敏到行尾/分号；引号内内容（含 `\"` 转义）一并消费；遇 `\r\n`/
/// `\n` 时仅当下一行是含非空白内容的 obs-fold 续行才继续，顶格新行立即停止并
/// 保留给后续输出。
fn header_value_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    let mut quote = None;
    let mut continuation = false;
    while end < bytes.len() {
        let byte = bytes[end];
        if let Some(expected) = quote {
            if byte == b'\\' {
                let next = end + 1;
                if next < bytes.len() && !matches!(bytes[next], b'\r' | b'\n') {
                    end += 2;
                } else {
                    end += 1;
                }
                continue;
            }
            if byte == expected {
                quote = None;
                end += 1;
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                match obs_fold_continuation(bytes, end) {
                    Some(consumed) => {
                        end += consumed;
                        continuation = true;
                    }
                    None => break,
                }
                continue;
            }
            end += 1;
            continue;
        }
        if byte == b';' && !continuation {
            break;
        }
        if matches!(byte, b'\r' | b'\n') {
            match obs_fold_continuation(bytes, end) {
                Some(consumed) => {
                    end += consumed;
                    continuation = true;
                }
                None => break,
            }
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
            end += 1;
        } else {
            end += 1;
        }
    }
    end
}

fn is_authorization_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("authorization")
}

/// 匹配非引号键（`accessToken=...` / `privateKey: ...` / `x-api-key: ...`）。
fn match_identifier_secret_at(
    bytes: &[u8],
    start: usize,
    identifier_end: usize,
) -> Option<SecretMatch> {
    let separator = match_separator(bytes, identifier_end, false)?;
    let key = std::str::from_utf8(&bytes[start..identifier_end]).ok()?;
    if !omni_core::is_sensitive_text_key(key) {
        return None;
    }
    Some(SecretMatch {
        len: separator.end - start,
        json_key: false,
        colon: separator.colon,
        authorization: is_authorization_key(key) && !separator.encoded,
    })
}

struct Separator {
    end: usize,
    encoded: bool,
    colon: bool,
}

/// 在 `bytes[pos..]` 处匹配键名后的 `:`/`=`（以及 URL 编码 `%3d`）。
///
/// `json_key` 模式下允许冒号前出现任意 ASCII 空白（覆盖 pretty-printed JSON 的
/// `"api_key"\n  :` 形态）；非 JSON 键仅允许同一行内的水平空白。
fn match_separator(bytes: &[u8], mut index: usize, json_key: bool) -> Option<Separator> {
    while index < bytes.len()
        && if json_key {
            matches!(bytes[index], b' ' | b'\t' | b'\r' | b'\n')
        } else {
            matches!(bytes[index], b' ' | b'\t')
        }
    {
        index += 1;
    }
    match bytes.get(index) {
        Some(b':') => Some(Separator {
            end: index + 1,
            encoded: false,
            colon: true,
        }),
        Some(b'=') => Some(Separator {
            end: index + 1,
            encoded: false,
            colon: false,
        }),
        _ => {
            if bytes.len() - index >= 3 && bytes[index..index + 3].eq_ignore_ascii_case(b"%3d") {
                Some(Separator {
                    end: index + 3,
                    encoded: true,
                    colon: false,
                })
            } else {
                None
            }
        }
    }
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// 内嵌敏感键的形态：内层值起点/终点与是否为冒号头/JSON 键/authorization。
struct NestedSecret {
    colon: bool,
    json_key: bool,
    authorization: bool,
    value_start: usize,
    value_end: usize,
}

/// 从 `[`/`{` 起点扫描配对闭合符并返回其后位置；未闭合/不匹配时 fail-closed
/// 返回输入末尾（整段脱敏）。只扫描该内层值本身，整体保持线性。
fn balanced_bracket_value_end(bytes: &[u8], start: usize) -> usize {
    let mut stack = vec![if bytes[start] == b'{' { b'}' } else { b']' }];
    let mut index = start + 1;
    let mut quote = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(expected) = quote {
            if byte == b'\\' {
                index = (index + 2).min(bytes.len());
                continue;
            }
            if byte == expected {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b']' | b'}' if stack.last() == Some(&byte) => {
                stack.pop();
                if stack.is_empty() {
                    return index + 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    bytes.len()
}

/// 计算内嵌敏感键值的结束位置，用于把外层值脱敏范围扩展到覆盖内层值。
///
/// 普通等号键的未加引号/方括号值已被外层扫描覆盖，无需扩展；引号值与
/// 冒号头（含 JSON 键冒号）需要单独计算终点，避免外层值在引号/空白处
/// 提前停止而泄漏内层值。
fn nested_value_end(bytes: &[u8], nested: &NestedSecret) -> usize {
    let value_start = nested.value_start;
    if value_start >= bytes.len()
        || matches!(bytes[value_start], b'}' | b',' | b']' | b'\r' | b'\n')
    {
        return value_start;
    }
    if nested.authorization || (nested.colon && !nested.json_key) {
        return header_value_end(bytes, value_start);
    }
    if matches!(bytes[value_start], b'"' | b'\'') {
        let quote = bytes[value_start];
        let mut end = value_start + 1;
        while end < bytes.len() {
            if bytes[end] == b'\\' {
                end = (end + 2).min(bytes.len());
                continue;
            }
            if bytes[end] == quote {
                end += 1;
                break;
            }
            end += 1;
        }
        return end;
    }
    if matches!(bytes[value_start], b'[' | b'{') {
        return balanced_bracket_value_end(bytes, value_start);
    }
    if nested.colon {
        return header_value_end(bytes, value_start);
    }
    scan_plain_value_end(bytes, value_start)
}

/// 判断内层候选键的值是否非空且终点确实超出外层值扫描范围。
fn nested_value_is_beyond(bytes: &[u8], nested: &NestedSecret, outer_end: usize) -> bool {
    let start = nested.value_start;
    start < bytes.len()
        && !matches!(bytes[start], b'}' | b',' | b']' | b'\r' | b'\n')
        && nested.value_end > outer_end
}

/// 单个内层候选键的评估结果。
enum NestedCandidate {
    /// 该候选不超出外层值范围，继续扫描下一个候选。
    Skip,
    /// 内层值在外层范围内结束，外层游标可直接推进到该终点。
    Advance(usize),
    /// 冒号头值已在外层值范围内结束，后续候选也不会超出，停止扫描。
    Stop,
    /// 内层值确实超出外层值范围，需要扩展外层终点。
    Extend(NestedSecret),
}

fn evaluate_nested_candidate(
    bytes: &[u8],
    separator: &Separator,
    key_start: usize,
    json_key: bool,
    authorization: bool,
    outer_end: usize,
) -> NestedCandidate {
    let value_start = nested_value_start(bytes, separator, key_start, json_key);
    let is_header = authorization || (separator.colon && !json_key);
    let starts_quote = value_start < bytes.len() && matches!(bytes[value_start], b'"' | b'\'');
    let starts_bracket = value_start < bytes.len() && matches!(bytes[value_start], b'[' | b'{');
    if value_start < outer_end && !is_header && !starts_quote && !starts_bracket {
        // 普通值已被外层单趟扫描覆盖，不可能超出 outer_end；
        // 跳过嵌套值扫描，避免长链输入反复扫描退化为 O(n²)。
        return NestedCandidate::Skip;
    }
    let mut nested = NestedSecret {
        colon: separator.colon,
        json_key,
        authorization,
        value_start,
        value_end: 0,
    };
    nested.value_end = nested_value_end(bytes, &nested);
    if nested_value_is_beyond(bytes, &nested, outer_end) {
        return NestedCandidate::Extend(nested);
    }
    if is_header && value_start < outer_end {
        return NestedCandidate::Stop;
    }
    if (starts_quote || starts_bracket) && nested.value_end <= outer_end {
        // 内层引号/括号值已完整落在外层值范围内：直接推进游标，跳过这段
        // 已扫描的嵌套范围，避免同一段方括号被反复重扫导致 O(n²)。
        return NestedCandidate::Advance(nested.value_end.max(separator.end));
    }
    NestedCandidate::Skip
}

/// 计算内层候选键的值起点（跳过键后空白）。
fn nested_value_start(
    bytes: &[u8],
    separator: &Separator,
    key_start: usize,
    json_key: bool,
) -> usize {
    let matched = SecretMatch {
        len: separator.end - key_start,
        json_key,
        colon: separator.colon,
        authorization: false,
    };
    skip_secret_value_whitespace(bytes, separator.end, &matched)
}

/// 判断外层值前缀 `bytes[start..end]` 内是否以凭据键开头/内嵌凭据键
/// （支持引号键与普通标识符键，分隔符允许出现在前缀末尾之后），且内层键的
/// 值位于外层值扫描范围之外。
///
/// 只扫描外层值区间本身，不向全文展开，避免嵌套检查退化为 O(n²)。
fn value_prefix_has_nested_secret_key(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> Option<NestedSecret> {
    let mut index = start;
    let outer_quote_start = matches!(bytes.get(start), Some(b'"' | b'\''));
    while index < end {
        let byte = bytes[index];
        if byte == b'"' {
            let mut cursor = index + 1;
            let mut closed = false;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'\\' => {
                        cursor += 1;
                        if cursor < bytes.len() {
                            if matches!(bytes[cursor], b'\r' | b'\n') {
                                break;
                            }
                            cursor += 1;
                        }
                    }
                    b'"' => {
                        cursor += 1;
                        closed = true;
                        break;
                    }
                    b'\r' | b'\n' => break,
                    _ => cursor += 1,
                }
            }
            if closed {
                if let Some(separator) = match_separator(bytes, cursor, true) {
                    let key_slice = &bytes[index + 1..cursor - 1];
                    let sensitive = if key_slice.contains(&b'\\') {
                        serde_json::from_slice::<String>(&bytes[index..cursor])
                            .ok()
                            .is_some_and(|key| omni_core::is_sensitive_key(&key))
                    } else {
                        std::str::from_utf8(key_slice)
                            .ok()
                            .is_some_and(omni_core::is_sensitive_key)
                    };
                    if sensitive {
                        match evaluate_nested_candidate(bytes, &separator, index, true, false, end)
                        {
                            NestedCandidate::Extend(nested) => return Some(nested),
                            NestedCandidate::Stop => return None,
                            NestedCandidate::Advance(next) => {
                                index = next;
                                continue;
                            }
                            NestedCandidate::Skip => {}
                        }
                    }
                }
            }
            if index == start && outer_quote_start {
                // 外层值本身是引号包裹：起始引号既可能是带分隔符的键
                // （`"api_key":"SECRET"`），其内部也可能以敏感键+分隔符
                // 结尾（`"token=" SECRET`）。两种形态都要继续检查。
                index += 1;
                continue;
            }
            index = cursor.max(index + 1);
            continue;
        }
        if is_identifier_byte(byte) && (index == start || !is_identifier_byte(bytes[index - 1])) {
            let identifier_start = index;
            let mut identifier_end = index;
            while identifier_end < bytes.len() && is_identifier_byte(bytes[identifier_end]) {
                identifier_end += 1;
            }
            if let Some(separator) = match_separator(bytes, identifier_end, false) {
                if let Ok(key) = std::str::from_utf8(&bytes[identifier_start..identifier_end]) {
                    if omni_core::is_sensitive_text_key(key) {
                        let authorization = is_authorization_key(key) && !separator.encoded;
                        match evaluate_nested_candidate(
                            bytes,
                            &separator,
                            identifier_start,
                            false,
                            authorization,
                            end,
                        ) {
                            NestedCandidate::Extend(nested) => return Some(nested),
                            NestedCandidate::Stop => return None,
                            NestedCandidate::Advance(next) => {
                                index = next.max(identifier_end);
                                continue;
                            }
                            NestedCandidate::Skip => {}
                        }
                    }
                }
            }
            index = identifier_end;
            continue;
        }
        index += 1;
    }
    None
}

/// 判断引号跨度内部是否包含可能的键值分隔符（`:`、`=` 或 URL 编码 `%3d`）。
///
/// 仅在闭合引号未构成敏感 JSON 键时用于决定是整体跳过该跨度（`"hello"`、
/// `""""""` 等普通文本，防止海量引号放大），还是进入跨度继续发现内嵌凭据
/// （如 `"foo token=SECRET"`）。
fn contains_secret_separator(bytes: &[u8]) -> bool {
    let mut index = 0_usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b':' || byte == b'=' {
            return true;
        }
        if byte == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].eq_ignore_ascii_case(&b'3')
            && bytes[index + 2].eq_ignore_ascii_case(&b'd')
        {
            return true;
        }
        index += 1;
    }
    false
}

/// 在 `text[from..]` 处匹配任一凭据参数名，返回位置与匹配信息。
///
/// 引号键单趟扫描到配对闭合引号（处理 `\"` 转义，遇 `\r`/`\n` 停止），支持
/// `\uXXXX` 等 JSON 转义解码；未闭合引号绝不跳到行尾，而是记录行尾边界后
/// 仅前进一字节继续扫描同行后续凭据（如 `error "token=SECRET`）。已确认无
/// 闭合引号的行内转义引号直接跳过，闭合引号跨度内部含 `:`/`=` 时记录跨度
/// 终点防止嵌套重扫，普通引号文本整体跳过，保证整段输入严格 O(n)。非引号
/// 键按 `[A-Za-z0-9_-]` 标识符整段扫描（不设 64 字节上限），未命中时直接
/// 跳到标识符末尾，每个字节最多扫描一次。
fn find_next_secret_key(
    text: &str,
    from: usize,
    state: &mut SecretScanState,
) -> Option<(usize, SecretMatch)> {
    let bytes = text.as_bytes();
    let mut position = from;
    while position < bytes.len() {
        let byte = bytes[position];
        if byte == b'"' {
            if position < state.unclosed_quote_line_end || position < state.quoted_span_end {
                // 已确认该行没有闭合引号（或处于已扫描的引号跨度内部）：当前引号
                // 只能是转义引号，直接前进继续扫描同行普通键值（如 token=SECRET）。
                position += 1;
                continue;
            }
            let mut cursor = position + 1;
            let mut closed = false;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'\\' => {
                        cursor += 1;
                        if cursor < bytes.len() {
                            if matches!(bytes[cursor], b'\r' | b'\n') {
                                break;
                            }
                            cursor += 1;
                        }
                    }
                    b'"' => {
                        cursor += 1;
                        closed = true;
                        break;
                    }
                    b'\r' | b'\n' => break,
                    _ => cursor += 1,
                }
            }
            if !closed {
                // 未闭合引号绝不跳过同行后续凭据：记录行尾边界后仅前进一字节，
                // 继续按普通键值扫描（如 `error "token=SECRET`）。边界跨调用保留，
                // 同一行后续匹配替换后不会再对转义引号重扫到行尾。
                state.unclosed_quote_line_end = cursor;
                position += 1;
                continue;
            }
            let key_end = cursor - 1;
            let key_slice = &bytes[position + 1..key_end];
            if contains_secret_separator(key_slice) {
                // 引号内部含 `=`/`:`（如 `"foo token=SECRET"`、
                // `"Authorization: Bearer ..."` 或 `"token=SECRET"` 作为 JSON
                // 键）：绝不因整段被判为敏感键而提前替换引号后的值，必须进入
                // 跨度继续扫描内部凭据；记录闭合引号位置为跨度终点（不含闭合
                // 引号），防止内部转义引号重扫，同时保留闭合引号作为相邻/重叠
                // 引号键开头的机会（如 `"token=x"token"=...`）。
                state.quoted_span_end = key_end;
                position += 1;
                continue;
            }
            if let Some(separator) = match_separator(bytes, cursor, true) {
                let decoded = if key_slice.contains(&b'\\') {
                    serde_json::from_str::<String>(&text[position..cursor])
                        .ok()
                        .map(|key| {
                            let authorization = is_authorization_key(&key) && !separator.encoded;
                            (omni_core::is_sensitive_key(&key), authorization)
                        })
                } else {
                    std::str::from_utf8(key_slice).ok().map(|key| {
                        let authorization = is_authorization_key(key) && !separator.encoded;
                        (omni_core::is_sensitive_key(key), authorization)
                    })
                };
                if let Some((true, authorization)) = decoded {
                    return Some((
                        position,
                        SecretMatch {
                            len: separator.end - position,
                            json_key: true,
                            colon: separator.colon,
                            authorization,
                        },
                    ));
                }
            }
            // 普通引号文本（如 `"hello"`、`""""""`）：跳到闭合引号处再
            // 评估它，既避免内部重复扫描，又不会漏掉 `"hello"token"=...`
            // 这种把闭合引号复用为下一个键开头的重叠形态。
            position = key_end;
            continue;
        }
        if is_identifier_byte(byte) {
            if position > 0 && is_identifier_byte(bytes[position - 1]) {
                position += 1;
                continue;
            }
            let identifier_start = position;
            let mut identifier_end = position;
            while identifier_end < bytes.len() && is_identifier_byte(bytes[identifier_end]) {
                identifier_end += 1;
            }
            if let Some(matched) =
                match_identifier_secret_at(bytes, identifier_start, identifier_end)
            {
                return Some((identifier_start, matched));
            }
            position = identifier_end;
            continue;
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
    fn redacts_structured_header_and_bodies_keys_in_json_only() {
        let bodies = redact_secrets_in_text(r#"{"bodies": ["SECRET"]}"#);
        assert_eq!(bodies, format!("{{\"bodies\":{}}}", omni_core::REDACTED));
        assert!(!bodies.contains("SECRET"), "leaked: {bodies}");
        assert_eq!(redact_secrets_in_text(&bodies), bodies);

        let header = redact_secrets_in_text(r#"{"header": "SECRET"}"#);
        assert_eq!(
            header,
            format!("{{\"header\":\"{}\"}}", omni_core::REDACTED)
        );
        assert!(!header.contains("SECRET"), "leaked: {header}");
        assert_eq!(redact_secrets_in_text(&header), header);

        // 结构化专属词段不得在自由文本日志中误伤普通字段。
        let log = "body=hello headers: 2 header: 2 bodies=2";
        assert_eq!(redact_secrets_in_text(log), log);
    }

    #[test]
    fn redacts_plural_sensitive_keys_in_text_and_json() {
        let text = "api_keys=SECRET_API_KEYS privateKeys=SECRET_PRIVATE_KEYS access_keys=SECRET_ACCESS_KEYS signingKeys=SECRET_SIGNING_KEYS device_keys=SECRET_DEVICE_KEYS keys=SECRET_KEYS tokens=SECRET_TOKENS";
        let redacted = redact_secrets_in_text(text);
        for secret in [
            "SECRET_API_KEYS",
            "SECRET_PRIVATE_KEYS",
            "SECRET_ACCESS_KEYS",
            "SECRET_SIGNING_KEYS",
            "SECRET_DEVICE_KEYS",
            "SECRET_KEYS",
            "SECRET_TOKENS",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        for key in [
            "api_keys=",
            "privateKeys=",
            "access_keys=",
            "signingKeys=",
            "device_keys=",
            "keys=",
            "tokens=",
        ] {
            assert!(
                redacted.contains(&format!("{key}{}", omni_core::REDACTED)),
                "missing redaction for {key}: {redacted}"
            );
        }

        let json = "{\"api_keys\":\"SECRET_JSON_API_KEYS\",\"privateKeys\":\"SECRET_JSON_PRIVATE_KEYS\",\"access_keys\":\"SECRET_JSON_ACCESS_KEYS\",\"signingKeys\":\"SECRET_JSON_SIGNING_KEYS\",\"device_keys\":\"SECRET_JSON_DEVICE_KEYS\",\"keys\":\"SECRET_JSON_KEYS\"}";
        let redacted_json = redact_secrets_in_text(json);
        for secret in [
            "SECRET_JSON_API_KEYS",
            "SECRET_JSON_PRIVATE_KEYS",
            "SECRET_JSON_ACCESS_KEYS",
            "SECRET_JSON_SIGNING_KEYS",
            "SECRET_JSON_DEVICE_KEYS",
            "SECRET_JSON_KEYS",
        ] {
            assert!(
                !redacted_json.contains(secret),
                "leaked {secret}: {redacted_json}"
            );
        }
        assert!(
            redacted_json.contains(omni_core::REDACTED),
            "missing redaction marker: {redacted_json}"
        );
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
    fn redacts_multiline_truncated_json_and_indented_free_text_values() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "{\"api_key\":{\n  \"nested\":\"SECRET\"".to_owned(),
                format!("{{\"api_key\":{redacted_value}"),
            ),
            (
                "{\"api_key\":[\n  \"SECRET\"".to_owned(),
                format!("{{\"api_key\":{redacted_value}"),
            ),
            (
                "api_key=[abc\nINFO ok".to_owned(),
                format!("api_key={redacted_value}\nINFO ok"),
            ),
            (
                "api_key=[\n  \"SECRET\"".to_owned(),
                format!("api_key={redacted_value}"),
            ),
            (
                "api_key=[abc\n  SECRET\nINFO ok".to_owned(),
                format!("api_key={redacted_value}\nINFO ok"),
            ),
            (
                "api_key={abc\n  SECRET\nINFO ok".to_owned(),
                format!("api_key={redacted_value}\nINFO ok"),
            ),
            (
                "api_key=[abc\n\n  SECRET\nINFO ok".to_owned(),
                format!("api_key={redacted_value}\nINFO ok"),
            ),
            (
                "api_key=[abc\n   \r\n  SECRET\nINFO ok".to_owned(),
                format!("api_key={redacted_value}\nINFO ok"),
            ),
            (
                "api_key=[abc\n\nINFO ok".to_owned(),
                format!("api_key={redacted_value}\n\nINFO ok"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert!(!redacted.contains("nested"), "leaked nested: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn redacts_credentials_after_unclosed_or_ordinary_quotes() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "error \"token=SECRET".to_owned(),
                format!("error \"token={redacted_value}"),
            ),
            (
                "error \"hello\" token=SECRET".to_owned(),
                format!("error \"hello\" token={redacted_value}"),
            ),
            (
                "error \"foo token=SECRET\"".to_owned(),
                format!("error \"foo token={redacted_value}\""),
            ),
            (
                "error \"foo=1\" token=SECRET".to_owned(),
                format!("error \"foo=1\" token={redacted_value}"),
            ),
            (
                "error \"token=SECRET\"".to_owned(),
                format!("error \"token={redacted_value}\""),
            ),
            (
                "\"hello\"token\"=SECRET".to_owned(),
                format!("\"hello\"token\"={redacted_value}"),
            ),
            (
                "\"token=x\"token\"=SECRET".to_owned(),
                format!("\"token={redacted_value}\"token\"={redacted_value}"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }

        // 引号内含凭据分隔符时，不得因整段被判为敏感键而跳过内部扫描。
        let quoted_credentials = [
            (
                "error \"foo token=SECRET\": next".to_owned(),
                format!("error \"foo token={redacted_value}\": next"),
            ),
            (
                "{\"token=SECRET\":42}".to_owned(),
                format!("{{\"token={redacted_value}\":42}}"),
            ),
            (
                "token=SECRET:".to_owned(),
                format!("token={redacted_value}"),
            ),
            (
                "token=SECRET=".to_owned(),
                format!("token={redacted_value}"),
            ),
            (
                "token=\"SECRET\":".to_owned(),
                format!("token=\"{redacted_value}\":"),
            ),
            ("key=SECRET=".to_owned(), format!("key={redacted_value}")),
            (
                "token=SECRET:foo".to_owned(),
                format!("token={redacted_value}"),
            ),
            (
                "cookiecloud=api_key= abc123".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=api_key = abc123".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=api_key=\tabc123".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=api_key= [abc123]".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=authorization= Bearer abc123".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=authorization=Bearer abc123".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=authorization=Bearer \"abc123\"".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "authorizations=authorization=Bearer abc123".to_owned(),
                format!("authorizations={redacted_value}"),
            ),
            (
                "tokenvalue=authorization=Bearer abc123".to_owned(),
                format!("tokenvalue={redacted_value}"),
            ),
            (
                "cookiecloud=Authorization=Basic abc123".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
        ];
        for (input, expected) in quoted_credentials {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
        let authorization = redact_secrets_in_text("\"Authorization: Bearer abc123\": 401");
        assert!(
            !authorization.contains("abc123"),
            "leaked bearer: {authorization}"
        );
        assert!(
            authorization.starts_with("\"Authorization:"),
            "{authorization}"
        );
        assert_eq!(redact_secrets_in_text(&authorization), authorization);

        // 外层敏感键的值内嵌更内层敏感键：不得吞掉内层键名后泄漏内层值。
        let nested_credentials = [
            (
                "cookiecloud=api_key=\"SECRET\"".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "authorizations=token=\"SECRET\"".to_owned(),
                format!("authorizations={redacted_value}"),
            ),
            (
                "tokenvalue=token=\"SECRET\"".to_owned(),
                format!("tokenvalue={redacted_value}"),
            ),
            (
                "cookiecloud=api_key=[\"SECRET\"]".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=api_key=[abc,SECRET]".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=api_key=[ \"SECRET\" ]".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=token=[\"SECRET\"]".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
            (
                "cookiecloud=api_key=[\"abc123\"]".to_owned(),
                format!("cookiecloud={redacted_value}"),
            ),
        ];
        for (input, expected) in nested_credentials {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
        let bracket_secret = redact_secrets_in_text("cookiecloud=api_key=[\"abc123\"]");
        assert!(
            !bracket_secret.contains("abc123"),
            "leaked {bracket_secret}"
        );
        let quoted_trailing = redact_secrets_in_text("cookiecloud=\"token=\" SECRET");
        assert_eq!(quoted_trailing, format!("cookiecloud=\"{redacted_value}\""));
        let nested_colon = redact_secrets_in_text("cookiecloud=token: \"SECRET\"");
        assert!(
            !nested_colon.contains("SECRET"),
            "leaked nested colon secret: {nested_colon}"
        );
        assert_eq!(redact_secrets_in_text(&nested_colon), nested_colon);
        for input in [
            "cookiecloud=\"api_key\":\"SECRET\"",
            "cookiecloud=api_key = \"SECRET\"",
            "{\"cookiecloud\":\"api_key\":\"SECRET\"}",
        ] {
            let redacted = redact_secrets_in_text(input);
            assert!(!redacted.contains("SECRET"), "leaked {input:?}: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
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
        let long_key_payload = format!("\"{}_token\":\"x\"", "a".repeat(1024 * 1024 - 12));
        let mut escaped_key_payload = "\"api\\u005fkey\":\"x\",".repeat((1024 * 1024) / 19);
        escaped_key_payload.push_str(&" ".repeat(1024 * 1024 - escaped_key_payload.len()));
        let crlf_indent_payload = "\r\n  ".repeat(1024 * 1024 / 4);
        let mut quoted_payload = "\"a=1\"".repeat((1024 * 1024) / 5);
        quoted_payload.push_str(&" ".repeat(1024 * 1024 - quoted_payload.len()));
        let escaped_token_payload = "token=SECRET \\\" ".repeat(65536);
        let mut quoted_token_payload = "\"token=SECRET\" ".repeat((1024 * 1024) / 15);
        quoted_token_payload.push_str(&" ".repeat(1024 * 1024 - quoted_token_payload.len()));
        let mut nested_plain_chain =
            format!("cookiecloud={}", "password=".repeat((512 * 1024 - 20) / 9));
        nested_plain_chain.push_str("\"SECRET\"");
        nested_plain_chain.push_str(&" ".repeat(1024 * 1024 - nested_plain_chain.len()));
        let mut nested_colon_chain =
            format!("cookiecloud={}", "token:".repeat((512 * 1024 - 32) / 6));
        nested_colon_chain.push_str("\nINFO ok");
        nested_colon_chain.push_str(&" ".repeat(1024 * 1024 - nested_colon_chain.len()));
        let mut nested_bracket_chain = format!("cookiecloud={}", "api_key=[".repeat(100_000));
        nested_bracket_chain.push_str(&" ".repeat(1024 * 1024 - nested_bracket_chain.len()));
        let cases = [
            ("escaped_quotes", "\\\"".repeat(512 * 1024)),
            ("quotes", "\"".repeat(1024 * 1024)),
            ("quoted_pairs", quoted_payload),
            ("tokens_with_escaped_quotes", escaped_token_payload),
            ("quoted_tokens", quoted_token_payload),
            ("nested_plain_chain", nested_plain_chain),
            ("nested_colon_chain", nested_colon_chain),
            ("nested_bracket_chain", nested_bracket_chain),
            ("https", "https://".repeat(128 * 1024)),
            ("api_key", "api_key:".repeat(128 * 1024)),
            ("brackets", bracket_payload),
            ("long_key", long_key_payload),
            ("escaped_keys", escaped_key_payload),
            ("crlf_indent", crlf_indent_payload),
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
            if name == "nested_bracket_chain" {
                assert_eq!(redacted, format!("cookiecloud={}", omni_core::REDACTED));
                assert!(
                    !redacted.contains("api_key="),
                    "{name} leaked nested key prefix"
                );
            }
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
    #[test]
    fn redacts_json_values_after_colon_newlines_and_preserves_formatting() {
        let cases = [
            (
                "{\"api_key\":\n  \"SECRET\"}".to_owned(),
                format!("{{\"api_key\":\n  \"{}\"}}", omni_core::REDACTED),
            ),
            (
                "{\"api_key\":\r\n  [\"SECRET\", \"S2\"]}".to_owned(),
                format!("{{\"api_key\":\r\n  {}}}", omni_core::REDACTED),
            ),
            (
                "{\"api_key\"\n  :\n  \"SECRET\"}".to_owned(),
                format!("{{\"api_key\"\n  :\n  \"{}\"}}", omni_core::REDACTED),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert!(!redacted.contains("S2"), "leaked S2: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&redact_secrets_in_text("{\"api_key\":\n  \"SECRET\"}"))
                .expect("redacted JSON remains parseable");
        assert_eq!(parsed["api_key"], omni_core::REDACTED);
    }

    #[test]
    fn preserves_closing_symbols_for_malformed_empty_json_values() {
        let redacted_value = omni_core::REDACTED;
        let newline_brace = redact_secrets_in_text("{\"api_key\":\n  }");
        assert_eq!(
            newline_brace,
            format!("{{\"api_key\":\n  {redacted_value}}}")
        );
        let comma = redact_secrets_in_text("{\"api_key\": ,}");
        assert_eq!(comma, format!("{{\"api_key\":{redacted_value},}}"));
        let bracket = redact_secrets_in_text("{\"api_key\":\n  ]");
        assert_eq!(bracket, format!("{{\"api_key\":\n  {redacted_value}]"));
        let eof = redact_secrets_in_text("{\"api_key\":\n  ");
        assert_eq!(eof, format!("{{\"api_key\":\n  {redacted_value}"));
        for input in [
            "{\"api_key\":\n  }",
            "{\"api_key\": ,}",
            "{\"api_key\":\n  ]",
            "{\"api_key\":\n  ",
        ] {
            let redacted = redact_secrets_in_text(input);
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn redacts_non_json_delimiter_prefixed_values_without_empty_boundary() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "api_key=]SECRET".to_owned(),
                format!("api_key={redacted_value}"),
            ),
            (
                "Authorization: }SECRET".to_owned(),
                format!("Authorization:{redacted_value}"),
            ),
            (
                "api_key=}SECRET".to_owned(),
                format!("api_key={redacted_value}"),
            ),
            (
                "api_key=,SECRET".to_owned(),
                format!("api_key={redacted_value}"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
        // 畸形 JSON 空值仍保留闭合符号，不吞掉外层 `}`。
        assert_eq!(
            redact_secrets_in_text("{\"api_key\":\n  }"),
            format!("{{\"api_key\":\n  {redacted_value}}}")
        );
    }

    #[test]
    fn redacts_http_obs_fold_headers_and_preserves_following_headers() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "Authorization:\r\n  Bearer SECRET".to_owned(),
                format!("Authorization:\r\n  {redacted_value}"),
            ),
            (
                "Authorization: Bearer PART1\r\n  PART2\r\nHost: example.com".to_owned(),
                format!("Authorization:{redacted_value}\r\nHost: example.com"),
            ),
            (
                "X-Api-Key:\n  SECRET\nHost: example.com".to_owned(),
                format!("X-Api-Key:\n  {redacted_value}\nHost: example.com"),
            ),
            (
                "X-Api-Key:\r\n\tSECRET\r\nHost: example.com".to_owned(),
                format!("X-Api-Key:\r\n\t{redacted_value}\r\nHost: example.com"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert!(!redacted.contains("PART1"), "leaked PART1: {redacted}");
            assert!(!redacted.contains("PART2"), "leaked PART2: {redacted}");
            if input.contains("Host: example.com") {
                assert!(
                    redacted.contains("Host: example.com"),
                    "following header swallowed: {redacted}"
                );
            }
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn never_crosses_top_level_newlines_for_empty_values() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "X-Api-Key:\nHost: example.com".to_owned(),
                format!("X-Api-Key:{redacted_value}\nHost: example.com"),
            ),
            (
                "Authorization:\nHost: example.com".to_owned(),
                format!("Authorization:{redacted_value}\nHost: example.com"),
            ),
            (
                "api_key=\nINFO server started".to_owned(),
                format!("api_key={redacted_value}\nINFO server started"),
            ),
            (
                "Authorization: Bearer PART1\r\nHost: example.com".to_owned(),
                format!("Authorization:{redacted_value}\r\nHost: example.com"),
            ),
            (
                "X-Api-Key:\r\nHost: example.com".to_owned(),
                format!("X-Api-Key:{redacted_value}\r\nHost: example.com"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(
                redacted.contains("Host: example.com") || redacted.contains("INFO server started"),
                "next line swallowed: {redacted}"
            );
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn redacts_camel_case_sensitive_keys_and_preserves_counts() {
        let input = "{\"apiKey\":\"S1\",\"accessToken\":\"S2\",\"refreshToken\":\"S3\",\"privateKey\":\"S4\",\"clientSecret\":\"S5\",\"xApiKey\":\"S6\",\"keyCount\":42}";
        let redacted = redact_secrets_in_text(input);
        assert_eq!(
            redacted,
            format!(
                "{{\"apiKey\":\"{v}\",\"accessToken\":\"{v}\",\"refreshToken\":\"{v}\",\"privateKey\":\"{v}\",\"clientSecret\":\"{v}\",\"xApiKey\":\"{v}\",\"keyCount\":42}}",
                v = omni_core::REDACTED
            )
        );
        for secret in ["S1", "S2", "S3", "S4", "S5", "S6"] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        let parsed: serde_json::Value = serde_json::from_str(&redacted).expect("parseable");
        assert_eq!(parsed["keyCount"], 42);

        let cases = [
            (
                "accessToken=SECRET_CAMEL_TOKEN".to_owned(),
                format!("accessToken={}", omni_core::REDACTED),
            ),
            (
                "privateKey: SECRET".to_owned(),
                format!("privateKey:{}", omni_core::REDACTED),
            ),
            (
                "x-api-key: SECRET".to_owned(),
                format!("x-api-key:{}", omni_core::REDACTED),
            ),
            (
                "user_api_key=SECRET".to_owned(),
                format!("user_api_key={}", omni_core::REDACTED),
            ),
            (
                "monkey=1 keyboard=1 keyCount=42".to_owned(),
                "monkey=1 keyboard=1 keyCount=42".to_owned(),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secrets_in_text(&input), expected, "input {input:?}");
        }
    }

    #[test]
    fn redacts_compound_credential_roots_and_keeps_short_word_compounds_visible() {
        let redacted_value = omni_core::REDACTED;
        let input = "mytoken=SECRET1 clientsecret=SECRET2 dbpassword=SECRET3 csrftoken=SECRET4 cookiecloud=SECRET5 myauthkey=SECRET6 servicecredential=SECRET7 monkey=1 keyboard=1 author=alice bypass=1 design=1 assign=1 opinion=1 somebody=1 secretary=alice tokenizer=1 secretive=1 cookiecutter=1";
        let redacted = redact_secrets_in_text(input);
        assert_eq!(
            redacted,
            format!(
                "mytoken={v} clientsecret={v} dbpassword={v} csrftoken={v} cookiecloud={v} myauthkey={v} servicecredential={v} monkey=1 keyboard=1 author=alice bypass=1 design=1 assign=1 opinion=1 somebody=1 secretary=alice tokenizer=1 secretive=1 cookiecutter=1",
                v = redacted_value
            )
        );
        for secret in [
            "SECRET1", "SECRET2", "SECRET3", "SECRET4", "SECRET5", "SECRET6", "SECRET7",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert_eq!(redact_secrets_in_text(&redacted), redacted);

        let json = r#"{"mytoken":"S1","clientsecret":"S2","dbpassword":"S3","csrftoken":"S4","secretary":"alice","monkey":"visible","tokenCount":3,"secretCount":4,"keyCount":5}"#;
        let redacted_json = redact_secrets_in_text(json);
        for secret in ["S1", "S2", "S3", "S4"] {
            assert!(
                !redacted_json.contains(secret),
                "leaked {secret}: {redacted_json}"
            );
        }
        let parsed: serde_json::Value = serde_json::from_str(&redacted_json).expect("parseable");
        for key in ["mytoken", "clientsecret", "dbpassword", "csrftoken"] {
            assert_eq!(parsed[key], redacted_value, "{key} must be redacted");
        }
        assert_eq!(parsed["secretary"], "alice");
        assert_eq!(parsed["monkey"], "visible");
        assert_eq!(parsed["tokenCount"], 3);
        assert_eq!(parsed["secretCount"], 4);
        assert_eq!(parsed["keyCount"], 5);
    }

    #[test]
    fn redacts_complete_json_object_values_without_leaking_nested_secrets() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "{\"api_key\":{\"nested\":\"SECRET\"}}".to_owned(),
                format!("{{\"api_key\":{redacted_value}}}"),
            ),
            (
                "{\"api_key\":\n  {\"nested\":\"SECRET\"}}".to_owned(),
                format!("{{\"api_key\":\n  {redacted_value}}}"),
            ),
            (
                "{\"api_key\":{}}".to_owned(),
                format!("{{\"api_key\":{redacted_value}}}"),
            ),
            (
                "{\"api_key\":{\"a\":{\"b\":[\"SECRET\",{\"c\":\"TOPSECRET\"}]}}}".to_owned(),
                format!("{{\"api_key\":{redacted_value}}}"),
            ),
            (
                "{\"api_key\":{\"brace\":\"}\",\"secret\":\"TOPSECRET\"}}".to_owned(),
                format!("{{\"api_key\":{redacted_value}}}"),
            ),
            (
                "{\"api_key\":\n  {\n    \"nested\": \"SECRET\"\n  }\n}".to_owned(),
                format!("{{\"api_key\":\n  {redacted_value}\n}}"),
            ),
            (
                "{\"api_key\":{\"nested\":\"SECRET\"".to_owned(),
                format!("{{\"api_key\":{redacted_value}"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert!(
                !redacted.contains("TOPSECRET"),
                "leaked TOPSECRET: {redacted}"
            );
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn redacts_new_credential_words_and_keeps_structured_text_split() {
        let redacted_value = omni_core::REDACTED;
        let query = "pin=1234&otp=654321&jwt=eyJ.x.y&pwd=s3cret&pass=s3cret&auth=Bearer+x";
        let redacted = redact_secrets_in_text(query);
        assert_eq!(
            redacted,
            format!(
                "pin={v}&otp={v}&jwt={v}&pwd={v}&pass={v}&auth={v}",
                v = redacted_value
            )
        );
        for secret in ["1234", "654321", "eyJ.x.y", "s3cret", "Bearer+x"] {
            assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
        }
        assert_eq!(redact_secrets_in_text(&redacted), redacted);

        let json = "{\"pin\":\"1234\",\"otp\":\"654321\",\"jwt\":\"eyJ.x.y\",\"pwd\":\"s3cret\",\"pass\":\"s3cret\",\"auth\":\"Bearer x\"}";
        let redacted_json = redact_secrets_in_text(json);
        assert_eq!(
            redacted_json,
            format!(
                "{{\"pin\":\"{v}\",\"otp\":\"{v}\",\"jwt\":\"{v}\",\"pwd\":\"{v}\",\"pass\":\"{v}\",\"auth\":\"{v}\"}}",
                v = redacted_value
            )
        );
        for secret in ["1234", "654321", "eyJ.x.y", "s3cret", "Bearer x"] {
            assert!(
                !redacted_json.contains(secret),
                "leaked {secret}: {redacted_json}"
            );
        }

        let structured = "{\"requestHeaders\":\"Bearer SECRET\",\"responseBody\":\"SECRET\",\"apiSig\":\"SECRET\",\"webhookSignature\":\"SECRET\"}";
        let redacted_structured = redact_secrets_in_text(structured);
        assert_eq!(
            redacted_structured,
            format!(
                "{{\"requestHeaders\":\"{v}\",\"responseBody\":\"{v}\",\"apiSig\":\"{v}\",\"webhookSignature\":\"{v}\"}}",
                v = redacted_value
            )
        );
        assert!(!redacted_structured.contains("SECRET"));
        assert_eq!(
            redact_secrets_in_text(&redacted_structured),
            redacted_structured
        );

        for plain in [
            "body=hello",
            "headers: 2",
            "body=hello headers: 2",
            "requestHeaders: visible",
            "responseBody: visible",
        ] {
            assert_eq!(
                redact_secrets_in_text(plain),
                plain,
                "plain text must stay visible: {plain}"
            );
        }
    }

    #[test]
    fn redacts_obs_fold_continuations_for_all_colon_headers() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "X-Api-Key: PART1\r\n  PART2\r\nHost: example.com".to_owned(),
                format!("X-Api-Key:{redacted_value}\r\nHost: example.com"),
            ),
            (
                "Cookie: a=b\r\n  c=d\r\nHost: example.com".to_owned(),
                format!("Cookie:{redacted_value}\r\nHost: example.com"),
            ),
            (
                "Proxy-Authorization: Basic A\r\n  B\r\nHost: example.com".to_owned(),
                format!("Proxy-Authorization:{redacted_value}\r\nHost: example.com"),
            ),
            (
                "X-Auth-Token: PART1\n\tPART2\nHost: example.com".to_owned(),
                format!("X-Auth-Token:{redacted_value}\nHost: example.com"),
            ),
            (
                "X-Api-Key: secret; next".to_owned(),
                format!("X-Api-Key:{redacted_value}; next"),
            ),
            (
                "Authorization: Bearer PART1\r\n  PART2\r\nHost: example.com".to_owned(),
                format!("Authorization:{redacted_value}\r\nHost: example.com"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            for secret in [
                "PART1", "PART2", "a=b", "c=d", "Basic A", "Basic B", "secret",
            ] {
                assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
            }
            if input.contains("Host: example.com") {
                assert!(
                    redacted.contains("Host: example.com"),
                    "following header swallowed: {redacted}"
                );
            }
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }

    #[test]
    fn redacts_long_and_json_escaped_keys() {
        let redacted_value = omni_core::REDACTED;
        let long_key = format!("{}_token", "a".repeat(70));
        assert_eq!(long_key.len(), 76);
        let input = format!("{long_key}=SECRET");
        let redacted = redact_secrets_in_text(&input);
        assert_eq!(redacted, format!("{long_key}={redacted_value}"));
        assert!(!redacted.contains("SECRET"));
        assert_eq!(redact_secrets_in_text(&redacted), redacted);

        let json_input = format!("{{\"{long_key}\":\"SECRET\"}}");
        let redacted_json = redact_secrets_in_text(&json_input);
        assert_eq!(
            redacted_json,
            format!("{{\"{long_key}\":\"{redacted_value}\"}}")
        );
        assert!(!redacted_json.contains("SECRET"));
        assert_eq!(redact_secrets_in_text(&redacted_json), redacted_json);

        let escaped = "{\"api\\u005fkey\":\"SECRET\",\"toke\\u006e\":\"SECRET\"}";
        let redacted_escaped = redact_secrets_in_text(escaped);
        assert_eq!(
            redacted_escaped,
            format!(
                "{{\"api\\u005fkey\":\"{v}\",\"toke\\u006e\":\"{v}\"}}",
                v = redacted_value
            )
        );
        assert!(!redacted_escaped.contains("SECRET"));
        assert_eq!(redact_secrets_in_text(&redacted_escaped), redacted_escaped);
    }

    #[test]
    fn redacts_non_ascii_prefixed_lowercase_sensitive_keys() {
        let redacted_value = omni_core::REDACTED;
        let cases = [
            (
                "{\"用户token\":\"SECRET\"}".to_owned(),
                format!("{{\"用户token\":\"{redacted_value}\"}}"),
            ),
            (
                "{\"étoken\":\"SECRET\"}".to_owned(),
                format!("{{\"étoken\":\"{redacted_value}\"}}"),
            ),
            (
                "用户token=SECRET".to_owned(),
                format!("用户token={redacted_value}"),
            ),
            (
                "étoken=SECRET".to_owned(),
                format!("étoken={redacted_value}"),
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_secrets_in_text(&input);
            assert_eq!(redacted, expected, "input {input:?}");
            assert!(!redacted.contains("SECRET"), "leaked SECRET: {redacted}");
            assert_eq!(
                redact_secrets_in_text(&redacted),
                redacted,
                "not idempotent: {input:?}"
            );
        }
    }
}
