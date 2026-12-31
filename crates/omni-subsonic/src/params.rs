//! Subsonic 请求参数解析：query 与 `application/x-www-form-urlencoded` body。
//!
//! 参数名区分大小写。重复参数一律 fail-closed：认证相关参数重复由认证阶段以
//! 错误码 40 拒绝（并计入限流），其余参数重复以错误码 10 拒绝。

use std::collections::HashSet;

use crate::error::ApiError;
use crate::response::OutputFormat;

/// 表单请求体上限（64 KiB）；超限返回错误码 10。
pub(crate) const MAX_FORM_BODY_BYTES: usize = 64 * 1024;

/// query 与 body 合并后的参数对总数上限；超限在认证之前返回错误码 10。
pub(crate) const MAX_PARAMS: usize = 256;

/// 认证相关参数名；这些名字的重复/冲突在认证阶段统一以错误码 40 拒绝。
pub(crate) const AUTH_PARAMS: [&str; 5] = ["apiKey", "u", "p", "t", "s"];

/// 已解析的请求参数（保留重复项，供 fail-closed 判定）。
///
/// 手写 `Debug` 只输出参数个数，绝不打印可能含 password/API Key 的值。
#[derive(Default, Clone)]
pub(crate) struct Params {
    pairs: Vec<(String, String)>,
}

impl std::fmt::Debug for Params {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Params")
            .field("pair_count", &self.pairs.len())
            .finish()
    }
}

impl Params {
    /// 由参数对构造。
    pub(crate) fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self { pairs }
    }

    /// 追加另一组参数（body 参数在 query 之后）。
    pub(crate) fn extend(&mut self, more: Vec<(String, String)>) {
        self.pairs.extend(more);
    }

    /// 某个名字出现的次数。
    pub(crate) fn count(&self, name: &str) -> usize {
        self.pairs.iter().filter(|(key, _)| key == name).count()
    }

    /// 是否出现过该名字（即使值为空）。
    pub(crate) fn has(&self, name: &str) -> bool {
        self.pairs.iter().any(|(key, _)| key == name)
    }

    /// 该名字的第一个值；调用方需先确认没有重复。
    pub(crate) fn first(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// 该名字的唯一值（重复时返回 `None`）。
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        let mut matches = self.pairs.iter().filter(|(key, _)| key == name);
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first.1.as_str())
    }

    /// 必填参数；缺失返回错误码 10。
    pub(crate) fn required(&self, name: &str) -> Result<&str, ApiError> {
        self.first(name).ok_or_else(|| ApiError::missing(name))
    }

    /// 参数对总数（query 与 body 合并后，含重复项）。
    pub(crate) fn len(&self) -> usize {
        self.pairs.len()
    }

    /// 参数总数上限校验；超过 [`MAX_PARAMS`] 返回错误码 10。
    ///
    /// 必须在认证之前调用，使超限请求既不消耗登录限流名额，也不触碰凭据校验。
    pub(crate) fn check_param_count(&self) -> Result<(), ApiError> {
        if self.len() > MAX_PARAMS {
            return Err(ApiError::invalid("Too many parameters"));
        }
        Ok(())
    }

    /// 第一个重复出现的非认证参数名（错误码 10）。
    ///
    /// 单遍 `HashSet` 判定，O(n)；认证相关参数名仍跳过（重复由认证阶段以错误码 40 拒绝）。
    pub(crate) fn duplicate_non_auth(&self) -> Option<&str> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.pairs.len());
        for (name, _) in &self.pairs {
            if AUTH_PARAMS.contains(&name.as_str()) || name == "c" {
                continue;
            }
            if !seen.insert(name.as_str()) {
                return Some(name.as_str());
            }
        }
        None
    }

    /// 解析可选的非负整数参数；负数、非数字或溢出返回错误码 10。
    pub(crate) fn parse_u64(&self, name: &str) -> Result<Option<u64>, ApiError> {
        match self.first(name) {
            None => Ok(None),
            Some(raw) => raw
                .parse::<u64>()
                .map(Some)
                .map_err(|_| ApiError::invalid(format!("Invalid parameter: {name}"))),
        }
    }
}

/// 解析 URL 编码字节（query 或表单 body）为参数对。
pub(crate) fn parse_pairs(bytes: &[u8]) -> Vec<(String, String)> {
    url::form_urlencoded::parse(bytes)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

/// 解析输出格式：`f=json` → JSON；`f=xml` 或省略 → XML；`jsonp`/未知/重复 → 错误码 10。
pub(crate) fn resolve_format(params: &Params) -> Result<OutputFormat, ApiError> {
    if params.count("f") > 1 {
        return Err(ApiError::invalid("Duplicate parameter: f"));
    }
    match params.first("f") {
        None => Ok(OutputFormat::Xml),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "xml" => Ok(OutputFormat::Xml),
            "json" => Ok(OutputFormat::Json),
            "jsonp" => Err(ApiError::invalid("JSONP output is not supported")),
            _ => Err(ApiError::invalid("Unsupported output format")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_PARAMS, Params, parse_pairs, resolve_format};
    use crate::response::OutputFormat;

    fn params(pairs: &[(&str, &str)]) -> Params {
        Params::from_pairs(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn parses_percent_encoding_and_plus_as_space() {
        let pairs = parse_pairs(b"u=alice&p=a+b%26c&empty=");
        assert_eq!(
            pairs,
            vec![
                ("u".to_owned(), "alice".to_owned()),
                ("p".to_owned(), "a b&c".to_owned()),
                ("empty".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn format_defaults_to_xml_and_accepts_json() {
        assert_eq!(resolve_format(&params(&[])).ok(), Some(OutputFormat::Xml));
        assert_eq!(
            resolve_format(&params(&[("f", "xml")])).ok(),
            Some(OutputFormat::Xml)
        );
        assert_eq!(
            resolve_format(&params(&[("f", "json")])).ok(),
            Some(OutputFormat::Json)
        );
        assert_eq!(
            resolve_format(&params(&[("f", "JSON")])).ok(),
            Some(OutputFormat::Json)
        );
    }

    #[test]
    fn format_rejects_jsonp_unknown_and_duplicate() {
        assert_eq!(
            resolve_format(&params(&[("f", "jsonp")]))
                .err()
                .map(|error| error.code),
            Some(10)
        );
        assert_eq!(
            resolve_format(&params(&[("f", "yaml")]))
                .err()
                .map(|error| error.code),
            Some(10)
        );
        assert_eq!(
            resolve_format(&params(&[("f", "json"), ("f", "json")]))
                .err()
                .map(|error| error.code),
            Some(10)
        );
    }

    #[test]
    fn duplicate_non_auth_is_detected_but_auth_duplicates_are_deferred() {
        let duplicate = params(&[("size", "1"), ("size", "2")]);
        assert_eq!(duplicate.duplicate_non_auth(), Some("size"));
        let auth_duplicate = params(&[("u", "a"), ("u", "b"), ("p", "x")]);
        assert_eq!(auth_duplicate.duplicate_non_auth(), None);
        assert_eq!(auth_duplicate.count("u"), 2);
        assert_eq!(auth_duplicate.get("u"), None);
    }

    #[test]
    fn param_count_cap_allows_256_and_rejects_257_with_code_10() {
        let at_limit: Vec<(String, String)> = (0..MAX_PARAMS)
            .map(|index| (format!("key{index}"), "value".to_owned()))
            .collect();
        let allowed = Params::from_pairs(at_limit.clone());
        assert_eq!(allowed.len(), MAX_PARAMS);
        assert!(allowed.check_param_count().is_ok());

        let mut over_limit = at_limit;
        over_limit.push(("one-too-many".to_owned(), "value".to_owned()));
        let rejected = Params::from_pairs(over_limit);
        assert_eq!(rejected.len(), MAX_PARAMS + 1);
        let error = rejected.check_param_count().expect_err("cap");
        assert_eq!(error.code, 10);
        assert_eq!(error.message, "Too many parameters");
    }

    #[test]
    fn duplicate_detection_is_single_pass_and_finds_the_last_duplicate() {
        const COUNT: usize = 5_000;
        let unique: Vec<(String, String)> = (0..COUNT)
            .map(|index| (format!("key{index}"), "value".to_owned()))
            .collect();
        let params = Params::from_pairs(unique.clone());
        let started = std::time::Instant::now();
        assert_eq!(params.duplicate_non_auth(), None);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "duplicate scan took {elapsed:?}"
        );
        // 5,000 个参数被总数上限立即拒绝（错误码 10）。
        let error = params.check_param_count().expect_err("cap");
        assert_eq!(error.code, 10);

        let mut with_duplicate = unique;
        with_duplicate.push((format!("key{}", COUNT - 1), "again".to_owned()));
        let params = Params::from_pairs(with_duplicate);
        let started = std::time::Instant::now();
        assert_eq!(params.duplicate_non_auth(), Some("key4999"));
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "duplicate scan took {elapsed:?}"
        );
    }

    #[test]
    fn parse_u64_rejects_negative_and_overflow() {
        let valid = params(&[("size", "500")]);
        assert_eq!(valid.parse_u64("size").ok().flatten(), Some(500));
        assert_eq!(valid.parse_u64("missing").ok().flatten(), None);
        for raw in ["-1", "abc", "18446744073709551616", "1.5"] {
            let invalid = params(&[("size", raw)]);
            assert_eq!(
                invalid.parse_u64("size").err().map(|error| error.code),
                Some(10),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn required_returns_missing_error_code_10() {
        let error = params(&[]).required("id").expect_err("missing");
        assert_eq!(error.code, 10);
        assert!(error.message.contains("id"));
    }
}
