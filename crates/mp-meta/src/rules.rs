//! MoviePilot-compatible custom recognition words.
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

use regex::Regex;

/// Maximum number of compiled rule sets kept in the process-wide cache.
const CACHE_CAPACITY: usize = 32;
/// Maximum accepted offset expression length.
const MAX_EXPR_LEN: usize = 128;

type RuleCache = Mutex<VecDeque<(Vec<String>, Arc<CustomWordRules>)>>;

static RULE_CACHE: LazyLock<RuleCache> = LazyLock::new(|| Mutex::new(VecDeque::new()));

fn rx(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(_) => match Regex::new("$^") {
            Ok(regex) => regex,
            Err(_) => panic!("the empty static regex must compile"),
        },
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

    /// Compile a list of MoviePilot custom-word lines.
    ///
    /// Empty lines, `@global` markers and `#` comment lines are ignored.
    /// Invalid regular expressions or offset expressions are skipped safely.
    #[must_use]
    pub fn compile(words: &[String]) -> Self {
        let rules = words
            .iter()
            .filter_map(|word| compile_rule(word))
            .collect::<Vec<_>>();
        Self { rules }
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
        let mut title = title.to_string();
        let mut subtitle = subtitle.to_string();
        let mut applied = Vec::new();

        for rule in &self.rules {
            match rule {
                Rule::Replace {
                    raw,
                    pattern,
                    replacement,
                } => {
                    let replaced = pattern.replace_all(&title, replacement.as_str());
                    if replaced != title {
                        title = replaced.into_owned();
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
                    if offset_with_subtitle(
                        &mut title,
                        &mut subtitle,
                        front.as_ref(),
                        back.as_ref(),
                        span.as_ref(),
                        expr.as_ref(),
                    ) {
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
                    let replaced = pattern.replace_all(&title, replacement.as_str());
                    if replaced == title {
                        continue;
                    }
                    title = replaced.into_owned();
                    // A combined rule only counts as applied when its offset step
                    // also succeeded; the replacement itself is kept either way.
                    if offset_with_subtitle(
                        &mut title,
                        &mut subtitle,
                        front.as_ref(),
                        back.as_ref(),
                        span.as_ref(),
                        expr.as_ref(),
                    ) {
                        applied.push(raw.clone());
                    }
                }
            }
        }

        (title, subtitle, applied)
    }
}

fn offset_with_subtitle(
    title: &mut String,
    subtitle: &mut String,
    front: Option<&Regex>,
    back: Option<&Regex>,
    span: Option<&Regex>,
    expr: Option<&Expr>,
) -> bool {
    let Some(expr) = expr else {
        return false;
    };
    if let Some(updated) = apply_offset(title, span, expr) {
        *title = updated;
        return true;
    }
    if subtitle.is_empty() {
        return false;
    }
    if let Some(updated) = apply_offset(subtitle, span, expr) {
        *subtitle = updated;
        return true;
    }
    let combined = format!("{title} {subtitle}");
    let front_ok = front.is_none_or(|re| re.is_match(&combined));
    let back_ok = back.is_none_or(|re| re.is_match(&combined));
    if !(front_ok && back_ok) {
        return false;
    }
    if let Some(updated) = shift_subtitle_episode(subtitle, expr) {
        *subtitle = updated;
        return true;
    }
    false
}

/// Replace digit runs inside the `mid` capture of each span match.
fn apply_offset(text: &str, span: Option<&Regex>, expr: &Expr) -> Option<String> {
    let span = span?;
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut changed = false;
    for caps in span.captures_iter(text) {
        let Some(mid) = caps.name("mid") else {
            continue;
        };
        let (replaced, did_change) = replace_digits(mid.as_str(), expr)?;
        if did_change {
            changed = true;
        }
        out.push_str(text.get(last..mid.start())?);
        out.push_str(&replaced);
        last = mid.end();
    }
    if !changed {
        return None;
    }
    out.push_str(text.get(last..)?);
    Some(out)
}

fn replace_digits(text: &str, expr: &Expr) -> Option<(String, bool)> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut cursor = 0usize;
    for found in regex::Regex::new(r"\d+").ok()?.find_iter(text) {
        out.push_str(text.get(cursor..found.start())?);
        let number = found.as_str().parse::<i64>().ok()?;
        let shifted = expr.eval(number)?;
        let width = if found.as_str().starts_with('0') {
            found.as_str().len()
        } else {
            0
        };
        if shifted < 0 {
            out.push('-');
            out.push_str(&format!(
                "{:0width$}",
                shifted.unsigned_abs(),
                width = width
            ));
        } else {
            out.push_str(&format!("{:0width$}", shifted, width = width));
        }
        cursor = found.end();
        changed = true;
    }
    out.push_str(text.get(cursor..)?);
    Some((out, changed))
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

fn compile_pattern(pattern: &str) -> Option<Regex> {
    if pattern.is_empty() {
        return None;
    }
    Regex::new(pattern).ok()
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
    let front = Regex::new(&front_norm).ok();
    let back = Regex::new(&back_norm).ok();
    // Inline flags such as `(?i)` are only valid at the start of a pattern;
    // lift them out of the front locator when building the combined span.
    let (flags, front_body) = match front_norm.strip_prefix("(?i)") {
        Some(rest) => ("(?i)", rest.to_string()),
        None => ("", front_norm.clone()),
    };
    let span_pattern = format!("{flags}(?:{front_body})(?P<mid>.*?)(?:{back_norm})");
    let span = Regex::new(&span_pattern).ok();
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
