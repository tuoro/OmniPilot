//! Legacy-compatible custom recognition words.
//!
//! Supported rule forms:
//! * block word: `词` (regex, removed from the text)
//! * replace: `被替换词 => 替换词`
//! * episode offset: `前定位词 <> 后定位词 >> EP+1`
//! * combined: `被替换词 => 替换词 && 前 <> 后 >> EP+1`
//!
//! Every regular expression is compiled once; execution is linear in the input
//! length. Invalid expressions are skipped instead of panicking.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};

use regex::{Regex, RegexBuilder};

/// Maximum number of compiled rule sets kept in the process-wide cache.
const CACHE_CAPACITY: usize = 32;
/// Maximum number of compiled custom rules accepted from one list.
const MAX_RULES: usize = 128;
/// Maximum accepted raw length (bytes) of a single custom rule line.
const MAX_RULE_BYTES: usize = 512;
/// Maximum total accepted raw length (bytes) across one custom rule batch.
const MAX_TOTAL_RULE_BYTES: usize = 16 * 1024;
/// Compact regex compiled-size budget per custom pattern (NFA + lazy DFA).
const REGEX_SIZE_LIMIT: usize = 64 * 1024;
/// Maximum number of matches applied for one rule in one `apply` call.
const MAX_MATCHES_PER_RULE: usize = 256;
/// Maximum number of matches applied across all rules in one `apply` call.
const MAX_TOTAL_MATCHES: usize = 1024;
/// Lower bound of the per-apply output budget.
const MIN_OUTPUT_BUDGET: usize = 8192;
/// Hard upper bound of the per-apply output budget (32 KiB).
const MAX_OUTPUT_BUDGET: usize = 32768;
/// Maximum accepted offset expression length.
const MAX_EXPR_LEN: usize = 128;

type RuleCache = Mutex<VecDeque<(Vec<String>, Arc<CustomWordRules>)>>;

static RULE_CACHE: LazyLock<RuleCache> = LazyLock::new(|| Mutex::new(VecDeque::new()));

fn rx(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("invalid static regex {pattern:?}: {error}"),
    }
}

static SUBTITLE_CN_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"第\s*(\d{1,4})\s*[集话話期幕]"));
static SUBTITLE_EPISODE_WORD: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)(?:Episode\s+|EP|E)(\d{1,4})(?:[^A-Za-z0-9_]|$)"));
static SUBTITLE_NUMBER_CN: LazyLock<Regex> = LazyLock::new(|| rx(r"(\d{1,4})\s*[集话話期幕]"));

#[derive(Debug, Clone)]
enum Rule {
    Replace {
        raw: String,
        pattern: Regex,
        replacement: String,
    },
    Offset {
        raw: String,
        front: Option<Regex>,
        back: Option<Regex>,
        span: Option<Regex>,
        expr: Option<Expr>,
    },
    Combined {
        raw: String,
        pattern: Regex,
        replacement: String,
        front: Option<Regex>,
        back: Option<Regex>,
        span: Option<Regex>,
        expr: Option<Expr>,
    },
}

/// Compiled custom recognition rules.
///
/// Build once with [`CustomWordRules::compile`] (or [`CustomWordRules::compile_cached`])
/// and reuse across calls. The value is immutable and cheap to share.
#[derive(Debug, Clone, Default)]
pub struct CustomWordRules {
    rules: Vec<Rule>,
}

impl CustomWordRules {
    /// Rules that do nothing.
    #[must_use]
    pub fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// Compile a list of custom-word lines.
    ///
    /// Empty lines, `@global` markers and `#` comment lines are ignored.
    /// Invalid regular expressions or offset expressions are skipped safely.
    #[must_use]
    pub fn compile(words: &[String]) -> Self {
        let mut rules = Vec::new();
        let mut total_bytes = 0_usize;
        for word in words {
            if rules.len() >= MAX_RULES {
                break;
            }
            let trimmed = word.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.eq_ignore_ascii_case("@global")
            {
                continue;
            }
            let next_total = total_bytes.saturating_add(word.len());
            if next_total > MAX_TOTAL_RULE_BYTES {
                break;
            }
            if let Some(rule) = compile_rule(word) {
                total_bytes = next_total;
                rules.push(rule);
            }
        }
        Self { rules }
    }

    /// 严格编译：任一条规则语法无效、过于复杂或超出批量预算时返回清晰错误。
    ///
    /// 与 [`Self::compile`] 的差异是后者对非法规则静默跳过；服务端入口使用本方法
    /// 以便把爆炸 NFA / 超限批次映射为 422 校验错误。
    pub fn try_compile(words: &[String]) -> Result<Self, String> {
        let mut rules = Vec::new();
        let mut total_bytes = 0_usize;
        for (index, word) in words.iter().enumerate() {
            let trimmed = word.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.eq_ignore_ascii_case("@global")
            {
                continue;
            }
            if trimmed.len() > MAX_RULE_BYTES {
                return Err(format!(
                    "第 {} 条自定义规则超过 {} 字节上限",
                    index + 1,
                    MAX_RULE_BYTES
                ));
            }
            if rules.len() >= MAX_RULES {
                return Err(format!("自定义规则数量超过上限 {MAX_RULES} 条"));
            }
            let next_total = total_bytes.saturating_add(word.len());
            if next_total > MAX_TOTAL_RULE_BYTES {
                return Err(format!(
                    "自定义规则总长度超过上限 {MAX_TOTAL_RULE_BYTES} 字节"
                ));
            }
            let Some(rule) = compile_rule(word) else {
                return Err(format!(
                    "第 {} 条自定义规则语法无效或正则过于复杂",
                    index + 1
                ));
            };
            total_bytes = next_total;
            rules.push(rule);
        }
        Ok(Self { rules })
    }

    /// Compile a rule set through a small process-wide LRU cache (32 entries).
    ///
    /// The cache is bounded and keyed by the trimmed rule list.
    #[must_use]
    pub fn compile_cached(words: &[String]) -> Arc<Self> {
        let key = words
            .iter()
            .map(|word| word.trim().to_string())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        if let Ok(mut cache) = RULE_CACHE.lock() {
            if let Some(position) = cache.iter().position(|(cached, _)| *cached == key) {
                if let Some(item) = cache.remove(position) {
                    let compiled = Arc::clone(&item.1);
                    cache.push_front(item);
                    return compiled;
                }
            }
        }
        let compiled = Arc::new(Self::compile(&key));
        if let Ok(mut cache) = RULE_CACHE.lock() {
            cache.push_front((key, Arc::clone(&compiled)));
            cache.truncate(CACHE_CAPACITY);
        }
        compiled
    }

    /// Whether no rule compiled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Number of compiled rules.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Apply all rules in order to a title and optional subtitle.
    ///
    /// Returns the rewritten title, rewritten subtitle and the original rule
    /// lines that actually changed the text (in application order).
    #[must_use]
    pub fn apply(&self, title: &str, subtitle: &str) -> (String, String, Vec<String>) {
        let budget = output_budget(title.len().saturating_add(subtitle.len()));
        let mut title = title.to_string();
        let mut subtitle = subtitle.to_string();
        let mut applied = Vec::new();
        let mut total_matches = 0usize;

        for rule in &self.rules {
            if total_matches >= MAX_TOTAL_MATCHES {
                break;
            }
            let cap = MAX_MATCHES_PER_RULE.min(MAX_TOTAL_MATCHES - total_matches);
            match rule {
                Rule::Replace {
                    raw,
                    pattern,
                    replacement,
                } => {
                    let (replaced, matches) =
                        bounded_replace(&title, pattern, replacement, cap, budget);
                    total_matches += matches;
                    if replaced != title {
                        title = replaced;
                        applied.push(raw.clone());
                    }
                }
                Rule::Offset {
                    raw,
                    front,
                    back,
                    span,
                    expr,
                } => {
                    let matches = apply_offset_rule(
                        &mut title,
                        &mut subtitle,
                        front.as_ref(),
                        back.as_ref(),
                        span.as_ref(),
                        expr.as_ref(),
                        cap,
                        budget,
                    );
                    total_matches += matches;
                    if matches > 0 {
                        applied.push(raw.clone());
                    }
                }
                Rule::Combined {
                    raw,
                    pattern,
                    replacement,
                    front,
                    back,
                    span,
                    expr,
                } => {
                    let (replaced, matches) =
                        bounded_replace(&title, pattern, replacement, cap, budget);
                    total_matches += matches;
                    if replaced == title {
                        continue;
                    }
                    title = replaced;
                    let remaining = MAX_TOTAL_MATCHES
                        .saturating_sub(total_matches)
                        .min(MAX_MATCHES_PER_RULE);
                    if remaining == 0 {
                        continue;
                    }
                    let offset_matches = apply_offset_rule(
                        &mut title,
                        &mut subtitle,
                        front.as_ref(),
                        back.as_ref(),
                        span.as_ref(),
                        expr.as_ref(),
                        remaining,
                        budget,
                    );
                    total_matches += offset_matches;
                    if offset_matches > 0 {
                        applied.push(raw.clone());
                    }
                }
            }
        }

        clamp_output(&mut title, &mut subtitle, budget);
        (title, subtitle, applied)
    }
}

fn output_budget(input_len: usize) -> usize {
    input_len
        .max(1)
        .saturating_mul(4)
        .clamp(MIN_OUTPUT_BUDGET, MAX_OUTPUT_BUDGET)
}

/// Append as much of `text` as fits under `limit`, never splitting a UTF-8
/// code point. Returns `true` when the whole slice was appended.
fn append_limited(out: &mut String, text: &str, limit: usize) -> bool {
    if out.len() >= limit {
        return text.is_empty();
    }
    let room = limit - out.len();
    if text.len() <= room {
        out.push_str(text);
        true
    } else {
        let mut cut = room.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push_str(&text[..cut]);
        false
    }
}

fn clamp_output(title: &mut String, subtitle: &mut String, budget: usize) {
    if title.len() > budget {
        let mut cut = budget;
        while cut > 0 && !title.is_char_boundary(cut) {
            cut -= 1;
        }
        title.truncate(cut);
    }
    let remaining = budget.saturating_sub(title.len());
    if subtitle.len() > remaining {
        let mut cut = remaining;
        while cut > 0 && !subtitle.is_char_boundary(cut) {
            cut -= 1;
        }
        subtitle.truncate(cut);
    }
}

fn capture_by_name<'a>(caps: &regex::Captures<'a>, name: &str) -> Option<&'a str> {
    if let Ok(index) = name.parse::<usize>() {
        caps.get(index).map(|matched| matched.as_str())
    } else {
        caps.name(name).map(|matched| matched.as_str())
    }
}

/// Expand a translated replacement template with a hard output limit.
fn expand_limited(
    caps: &regex::Captures<'_>,
    replacement: &str,
    out: &mut String,
    limit: usize,
) -> bool {
    let bytes = replacement.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'$' {
            if bytes.get(index + 1) == Some(&b'$') {
                if !append_limited(out, "$", limit) {
                    return false;
                }
                index += 2;
                continue;
            }
            if bytes.get(index + 1) == Some(&b'{') {
                if let Some(relative) = replacement[index + 2..].find('}') {
                    let name = &replacement[index + 2..index + 2 + relative];
                    if let Some(value) = capture_by_name(caps, name) {
                        if !append_limited(out, value, limit) {
                            return false;
                        }
                    }
                    index = index + 2 + relative + 1;
                    continue;
                }
            }
            let mut end = index + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > index + 1 {
                let name = &replacement[index + 1..end];
                if let Some(value) = capture_by_name(caps, name) {
                    if !append_limited(out, value, limit) {
                        return false;
                    }
                }
                index = end;
                continue;
            }
        }
        let Some(character) = replacement[index..].chars().next() else {
            break;
        };
        let mut buffer = [0u8; 4];
        let encoded = character.encode_utf8(&mut buffer);
        if !append_limited(out, encoded, limit) {
            return false;
        }
        index += character.len_utf8();
    }
    true
}

/// Replace matches manually with per-rule and output budgets.
fn bounded_replace(
    text: &str,
    pattern: &Regex,
    replacement: &str,
    max_matches: usize,
    limit: usize,
) -> (String, usize) {
    let mut iterator = pattern.captures_iter(text);
    let Some(first) = iterator.next() else {
        return (text.to_string(), 0);
    };
    let mut out = String::with_capacity(text.len().min(limit).max(64));
    let mut last = 0usize;
    let mut matches = 0usize;
    let mut budget_hit = false;
    let mut current = Some(first);
    while let Some(caps) = current {
        let Some(whole) = caps.get(0) else {
            break;
        };
        if !append_limited(&mut out, &text[last..whole.start()], limit) {
            budget_hit = true;
            break;
        }
        if !expand_limited(&caps, replacement, &mut out, limit) {
            budget_hit = true;
            break;
        }
        last = whole.end();
        matches += 1;
        if matches >= max_matches {
            break;
        }
        current = iterator.next();
    }
    if !budget_hit {
        let _ = append_limited(&mut out, &text[last..], limit);
    }
    (out, matches)
}

/// Apply an offset rule to the title first, then the subtitle, then fall back
/// to shifting a subtitle episode when both locators match the combined text.
#[allow(clippy::too_many_arguments)]
fn apply_offset_rule(
    title: &mut String,
    subtitle: &mut String,
    front: Option<&Regex>,
    back: Option<&Regex>,
    span: Option<&Regex>,
    expr: Option<&Expr>,
    max_matches: usize,
    limit: usize,
) -> usize {
    let Some(expr) = expr else {
        return 0;
    };
    if let Some((updated, matches)) = apply_offset(title, span, expr, max_matches, limit) {
        if matches > 0 {
            *title = updated;
            return matches;
        }
    }
    if subtitle.is_empty() {
        return 0;
    }
    if let Some((updated, matches)) = apply_offset(subtitle, span, expr, max_matches, limit) {
        if matches > 0 {
            *subtitle = updated;
            return matches;
        }
    }
    if title.len().saturating_add(subtitle.len()) > MAX_OUTPUT_BUDGET {
        return 0;
    }
    let combined = format!("{title} {subtitle}");
    let front_ok = front.is_none_or(|regex| regex.is_match(&combined));
    let back_ok = back.is_none_or(|regex| regex.is_match(&combined));
    if !(front_ok && back_ok) {
        return 0;
    }
    if let Some(updated) = shift_subtitle_episode(subtitle, expr) {
        *subtitle = updated;
        return 1;
    }
    0
}

/// Replace digit runs inside the `mid` capture of each span match.
fn apply_offset(
    text: &str,
    span: Option<&Regex>,
    expr: &Expr,
    max_matches: usize,
    limit: usize,
) -> Option<(String, usize)> {
    let span = span?;
    let mut iterator = span.captures_iter(text);
    let first = iterator.next()?;
    let mut out = String::with_capacity(text.len().min(limit).max(64));
    let mut last = 0usize;
    let mut matches = 0usize;
    let mut changed = false;
    let mut budget_hit = false;
    let mut current = Some(first);
    while let Some(caps) = current {
        let Some(mid) = caps.name("mid") else {
            break;
        };
        if !append_limited(&mut out, &text[last..mid.start()], limit) {
            budget_hit = true;
            break;
        }
        let (replaced, did_change) =
            replace_digits(mid.as_str(), expr, limit.saturating_sub(out.len()));
        if did_change {
            changed = true;
        }
        if !append_limited(&mut out, &replaced, limit) {
            budget_hit = true;
            break;
        }
        last = mid.end();
        matches += 1;
        if matches >= max_matches {
            break;
        }
        current = iterator.next();
    }
    if !budget_hit {
        let _ = append_limited(&mut out, &text[last..], limit);
    }
    if !changed {
        return None;
    }
    Some((out, matches))
}

/// Replace ASCII digit runs using a linear scan (no regex compilation here).
fn replace_digits(text: &str, expr: &Expr, limit: usize) -> (String, bool) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len().min(limit));
    let mut index = 0usize;
    let mut last = 0usize;
    let mut changed = false;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            let run = &text[start..index];
            let shifted = run.parse::<i64>().ok().and_then(|value| expr.eval(value));
            if let Some(shifted) = shifted {
                if !append_limited(&mut out, &text[last..start], limit) {
                    return (out, changed);
                }
                let width = if run.starts_with('0') { run.len() } else { 0 };
                let formatted = if shifted < 0 {
                    format!("-{:0width$}", shifted.unsigned_abs(), width = width)
                } else {
                    format!("{:0width$}", shifted, width = width)
                };
                if !append_limited(&mut out, &formatted, limit) {
                    return (out, true);
                }
                last = index;
                changed = true;
            }
        } else {
            index += 1;
        }
    }
    let _ = append_limited(&mut out, &text[last..], limit);
    (out, changed)
}

fn shift_subtitle_episode(subtitle: &str, expr: &Expr) -> Option<String> {
    for regex in [
        &*SUBTITLE_CN_EPISODE,
        &*SUBTITLE_EPISODE_WORD,
        &*SUBTITLE_NUMBER_CN,
    ] {
        if let Some(caps) = regex.captures(subtitle) {
            let whole = caps.get(0)?;
            let number = caps.get(1)?;
            let value = number.as_str().parse::<i64>().ok()?;
            let shifted = expr.eval(value)?;
            let width = if number.as_str().starts_with('0') {
                number.as_str().len()
            } else {
                0
            };
            let replacement = if shifted < 0 {
                format!("-{:0width$}", shifted.unsigned_abs(), width = width)
            } else {
                format!("{:0width$}", shifted, width = width)
            };
            let mut out = String::with_capacity(subtitle.len() + 4);
            out.push_str(subtitle.get(..number.start())?);
            out.push_str(&replacement);
            out.push_str(subtitle.get(number.end()..)?);
            let _ = whole;
            return Some(out);
        }
    }
    None
}

fn compile_rule(raw: &str) -> Option<Rule> {
    if raw.len() > MAX_RULE_BYTES {
        return None;
    }
    let text = raw.trim();
    if text.is_empty() || text.starts_with('#') || text.eq_ignore_ascii_case("@global") {
        return None;
    }

    if let Some((replace_part, offset_part)) = text.split_once("&&") {
        let (pattern_text, replacement_text) = replace_part.split_once("=>")?;
        let (locator_part, expr_text) = offset_part.rsplit_once(">>")?;
        let (front_text, back_text) = locator_part.split_once("<>")?;
        let pattern = compile_pattern(pattern_text.trim())?;
        let (front, back, span, expr) = compile_offset(front_text, back_text, expr_text);
        return Some(Rule::Combined {
            raw: raw.trim().to_string(),
            pattern,
            replacement: translate_replacement(replacement_text.trim()),
            front,
            back,
            span,
            expr,
        });
    }

    if let Some((pattern_text, replacement_text)) = text.split_once("=>") {
        let pattern = compile_pattern(pattern_text.trim())?;
        return Some(Rule::Replace {
            raw: raw.trim().to_string(),
            pattern,
            replacement: translate_replacement(replacement_text.trim()),
        });
    }

    if text.contains("<>") && text.contains(">>") {
        let (locator_part, expr_text) = text.rsplit_once(">>")?;
        let (front_text, back_text) = locator_part.split_once("<>")?;
        let (front, back, span, expr) = compile_offset(front_text, back_text, expr_text);
        return Some(Rule::Offset {
            raw: raw.trim().to_string(),
            front,
            back,
            span,
            expr,
        });
    }

    let pattern = compile_pattern(text)?;
    Some(Rule::Replace {
        raw: raw.trim().to_string(),
        pattern,
        replacement: String::new(),
    })
}

fn compile_bounded_regex(pattern: &str) -> Option<Regex> {
    if pattern.is_empty() || pattern.len() > MAX_RULE_BYTES {
        return None;
    }
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .ok()
}

fn compile_pattern(pattern: &str) -> Option<Regex> {
    if pattern.is_empty() {
        return None;
    }
    let regex = compile_bounded_regex(pattern)?;
    // Empty-match patterns (e.g. `x*`, `.*`) would explode output on every
    // position and are rejected as unsafe custom words.
    if regex.is_match("") {
        return None;
    }
    Some(regex)
}

/// Compile a `front <> back >> expr` locator triple.
fn compile_offset(
    front_text: &str,
    back_text: &str,
    expr_text: &str,
) -> (Option<Regex>, Option<Regex>, Option<Regex>, Option<Expr>) {
    let expr = parse_expr(expr_text.trim());
    let Some(front_norm) = normalize_locator(front_text) else {
        return (None, None, None, None);
    };
    let Some(back_norm) = normalize_locator(back_text) else {
        return (None, None, None, None);
    };
    if front_norm.is_empty() || back_norm.is_empty() {
        return (None, None, None, None);
    }
    let front = compile_bounded_regex(&front_norm);
    let back = compile_bounded_regex(&back_norm);
    // Inline flags such as `(?i)` are only valid at the start of a pattern;
    // lift them out of the front locator when building the combined span.
    let (flags, front_body) = match front_norm.strip_prefix("(?i)") {
        Some(rest) => ("(?i)", rest.to_string()),
        None => ("", front_norm.clone()),
    };
    let span_pattern = format!("{flags}(?:{front_body})(?P<mid>.*?)(?:{back_norm})");
    let span = compile_bounded_regex(&span_pattern);
    if front.is_none() || back.is_none() || span.is_none() {
        return (None, None, None, None);
    }
    (front, back, span, expr)
}

/// Convert a trailing look-ahead suffix such as `(?=[\W_])` into a consuming
/// pattern (the regex crate intentionally has no look-around). Other
/// look-around forms are rejected so the rule is skipped instead of misapplied.
fn normalize_locator(pattern: &str) -> Option<String> {
    let text = pattern.trim();
    if text.is_empty() {
        return Some(String::new());
    }
    if let Some(inner) = text
        .strip_prefix("(?=")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        if inner.contains("(?=") || inner.contains("(?!") || inner.contains("(?<") {
            return None;
        }
        return Some(format!("(?:{inner})"));
    }
    if text.contains("(?=")
        || text.contains("(?!")
        || text.contains("(?<=")
        || text.contains("(?<!")
        || text.contains("(?=")
    {
        return None;
    }
    Some(text.to_string())
}

/// Translate Python `re.sub` replacement syntax to the regex crate's syntax.
fn translate_replacement(replacement: &str) -> String {
    let mut out = String::with_capacity(replacement.len());
    let chars = replacement.chars().collect::<Vec<_>>();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '$' {
            out.push_str("$$");
            index += 1;
            continue;
        }
        if ch == '\\' {
            if let Some(next) = chars.get(index + 1).copied() {
                if next.is_ascii_digit() {
                    out.push_str("${");
                    out.push(next);
                    out.push('}');
                    index += 2;
                    continue;
                }
                if next == 'g' && chars.get(index + 2) == Some(&'<') {
                    if let Some(end) = chars[index + 3..].iter().position(|item| *item == '>') {
                        let name = chars[index + 3..index + 3 + end].iter().collect::<String>();
                        out.push_str("${");
                        out.push_str(&name);
                        out.push('}');
                        index = index + 4 + end;
                        continue;
                    }
                }
                if next == '\\' {
                    out.push('\\');
                    index += 2;
                    continue;
                }
                out.push(next);
                index += 2;
                continue;
            }
        }
        out.push(ch);
        index += 1;
    }
    out
}

#[derive(Debug, Clone)]
enum Expr {
    Number(i64),
    Episode,
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    Mod(Box<Expr>, Box<Expr>),
    Neg(Box<Expr>),
}

impl Expr {
    fn eval(&self, episode: i64) -> Option<i64> {
        match self {
            Expr::Number(value) => Some(*value),
            Expr::Episode => Some(episode),
            Expr::Add(left, right) => Some(left.eval(episode)?.checked_add(right.eval(episode)?)?),
            Expr::Sub(left, right) => Some(left.eval(episode)?.checked_sub(right.eval(episode)?)?),
            Expr::Mul(left, right) => Some(left.eval(episode)?.checked_mul(right.eval(episode)?)?),
            Expr::Div(left, right) => left.eval(episode)?.checked_div(right.eval(episode)?),
            Expr::Mod(left, right) => left.eval(episode)?.checked_rem(right.eval(episode)?),
            Expr::Neg(inner) => inner.eval(episode)?.checked_neg(),
        }
    }
}

fn parse_expr(text: &str) -> Option<Expr> {
    if text.is_empty() || text.len() > MAX_EXPR_LEN {
        return None;
    }
    let mut parser = ExprParser {
        bytes: text.as_bytes(),
        position: 0,
    };
    let expr = parser.parse_sum()?;
    parser.skip_spaces();
    if parser.position == parser.bytes.len() {
        Some(expr)
    } else {
        None
    }
}

struct ExprParser<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl ExprParser<'_> {
    fn skip_spaces(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn parse_sum(&mut self) -> Option<Expr> {
        let mut left = self.parse_product()?;
        loop {
            self.skip_spaces();
            match self.peek() {
                Some(b'+') => {
                    self.position += 1;
                    let right = self.parse_product()?;
                    left = Expr::Add(Box::new(left), Box::new(right));
                }
                Some(b'-') => {
                    self.position += 1;
                    let right = self.parse_product()?;
                    left = Expr::Sub(Box::new(left), Box::new(right));
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_product(&mut self) -> Option<Expr> {
        let mut left = self.parse_factor()?;
        loop {
            self.skip_spaces();
            match self.peek() {
                Some(b'*') => {
                    self.position += 1;
                    let right = self.parse_factor()?;
                    left = Expr::Mul(Box::new(left), Box::new(right));
                }
                Some(b'/') => {
                    self.position += 1;
                    let right = self.parse_factor()?;
                    left = Expr::Div(Box::new(left), Box::new(right));
                }
                Some(b'%') => {
                    self.position += 1;
                    let right = self.parse_factor()?;
                    left = Expr::Mod(Box::new(left), Box::new(right));
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_factor(&mut self) -> Option<Expr> {
        self.skip_spaces();
        match self.peek()? {
            b'+' => {
                self.position += 1;
                self.parse_factor()
            }
            b'-' => {
                self.position += 1;
                Some(Expr::Neg(Box::new(self.parse_factor()?)))
            }
            b'(' => {
                self.position += 1;
                let inner = self.parse_sum()?;
                self.skip_spaces();
                if self.peek() == Some(b')') {
                    self.position += 1;
                    Some(inner)
                } else {
                    None
                }
            }
            b'E' => {
                if self.bytes.get(self.position..self.position + 2) == Some(b"EP") {
                    self.position += 2;
                    Some(Expr::Episode)
                } else {
                    None
                }
            }
            byte if byte.is_ascii_digit() => {
                let start = self.position;
                while self.peek().is_some_and(|item| item.is_ascii_digit()) {
                    self.position += 1;
                }
                let text = std::str::from_utf8(self.bytes.get(start..self.position)?).ok()?;
                Some(Expr::Number(text.parse::<i64>().ok()?))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod static_pattern_tests {
    use super::*;

    #[test]
    fn all_static_regexes_compile() {
        let _ = &*RULE_CACHE;
        let _ = &*SUBTITLE_CN_EPISODE;
        let _ = &*SUBTITLE_EPISODE_WORD;
        let _ = &*SUBTITLE_NUMBER_CN;
    }
}
