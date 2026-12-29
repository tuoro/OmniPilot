//! 跨站去重键与确定性去重/排序辅助。
//!
//! 去重键优先级：
//! 1. 种子链接中磁力链的 `xt=urn:btih:` infohash（40 位十六进制或 32 位 base32，
//!    统一归一为 40 位小写十六进制）；
//! 2. 规范化后的种子链接 URL（小写 scheme/host、去 fragment、排序 query）；
//! 3. `(站点域名, 规范化标题, 大小)` 回退键。

use std::cmp::Ordering;
use std::collections::HashMap;

use url::Url;

use crate::search::types::{SearchContext, TorrentInfo};

/// 规范化标题用于匹配/回退去重键：小写、仅保留 Unicode 字母数字。
#[must_use]
pub fn normalize_title_for_match(raw: &str) -> String {
    raw.chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// 计算一条搜索结果的去重键。
///
/// 键带前缀区分来源：`ih:<hex>`（infohash）、`url:<normalized>`（规范化
/// 种子链接）、`t:<domain>|<normalized-title>|<size>`（回退键）。
/// 回退键在 `size == 0` 且无 enclosure 时额外纳入规范化 `page_url`
/// （无则规范化 description），避免把不同版本误合并为同一条。
#[must_use]
pub fn dedup_key(context: &SearchContext) -> String {
    let Some(torrent) = context.torrent_info.as_ref() else {
        return "empty:".to_owned();
    };
    if let Some(infohash) = torrent.enclosure.as_deref().and_then(magnet_infohash) {
        return format!("ih:{infohash}");
    }
    if let Some(url) = torrent.enclosure.as_deref().and_then(normalized_enclosure) {
        return format!("url:{url}");
    }
    let title = normalize_title_for_match(torrent.title.as_deref().unwrap_or(""));
    let mut key = format!("t:{}|{title}|{}", torrent_domain(torrent), torrent.size);
    if torrent.size == 0 {
        let extra = torrent
            .page_url
            .as_deref()
            .and_then(normalized_enclosure)
            .or_else(|| {
                torrent
                    .description
                    .as_deref()
                    .map(normalize_title_for_match)
                    .filter(|value| !value.is_empty())
            });
        if let Some(extra) = extra {
            key.push('|');
            key.push_str(&extra);
        }
    }
    key
}

/// 推导种子的站点域名（用于去重回退键与种子缓存键）。
///
/// 依次取 `page_url` 主机、`enclosure` 主机，最后回退到小写的 `site_name`。
#[must_use]
pub(crate) fn torrent_domain(torrent: &TorrentInfo) -> String {
    for raw in [torrent.page_url.as_deref(), torrent.enclosure.as_deref()] {
        if let Some(host) = raw
            .and_then(|value| Url::parse(value).ok())
            .and_then(|url| url.host_str().map(str::to_owned))
        {
            return normalize_host(&host);
        }
    }
    torrent
        .site_name
        .as_deref()
        .map(|name| name.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

/// 规范化主机名：小写、去末尾点与 `www.` 前缀。
fn normalize_host(host: &str) -> String {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower.strip_prefix("www.").unwrap_or(&lower).to_owned()
}

/// 从磁力链提取并归一化 infohash。
fn magnet_infohash(enclosure: &str) -> Option<String> {
    let trimmed = enclosure.trim();
    if !trimmed.to_ascii_lowercase().starts_with("magnet:") {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    for (key, value) in url.query_pairs() {
        if !key.eq_ignore_ascii_case("xt") {
            continue;
        }
        let lower = value.to_ascii_lowercase();
        let Some(hash) = lower.strip_prefix("urn:btih:") else {
            continue;
        };
        if let Some(hex) = normalize_infohash(hash) {
            return Some(hex);
        }
    }
    None
}

/// 把 40 位十六进制或 32 位 base32 infohash 归一为 40 位小写十六进制。
fn normalize_infohash(raw: &str) -> Option<String> {
    if raw.len() == 40 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(raw.to_ascii_lowercase());
    }
    if raw.len() == 32 {
        return base32_to_hex(raw);
    }
    None
}

/// RFC 4648 base32（无填充）解码 32 字符为 20 字节并转十六进制。
fn base32_to_hex(raw: &str) -> Option<String> {
    if raw.len() != 32 {
        return None;
    }
    let mut accumulator: u64 = 0;
    let mut bits: u32 = 0;
    let mut bytes = Vec::with_capacity(20);
    for ch in raw.chars() {
        let value = match ch.to_ascii_uppercase() {
            'A'..='Z' => ch.to_ascii_uppercase() as u8 - b'A',
            '2'..='7' => ch.to_ascii_uppercase() as u8 - b'2' + 26,
            _ => return None,
        };
        accumulator = (accumulator << 5) | u64::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((accumulator >> bits) & 0xff) as u8);
            accumulator &= if bits == 0 { 0 } else { (1u64 << bits) - 1 };
        }
    }
    if bytes.len() != 20 {
        return None;
    }
    Some(hex_encode(&bytes))
}

/// 小写十六进制编码。
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 规范化种子链接 URL：小写 scheme/host、去默认端口、去 fragment、排序 query、
/// 去非根路径末尾斜杠；无法解析时退化为小写原文。
fn normalized_enclosure(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(mut url) = Url::parse(trimmed) else {
        return Some(trimmed.to_ascii_lowercase());
    };
    url.set_fragment(None);
    let default_port = matches!(
        (url.scheme(), url.port()),
        ("http", Some(80)) | ("https", Some(443))
    );
    if default_port {
        let _ = url.set_port(None);
    }
    if let Some(query) = url.query() {
        let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        pairs.sort();
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        url.set_query(Some(&encoded));
    }
    let path = url.path().to_owned();
    if path.len() > 1 && path.ends_with('/') {
        let trimmed_path = path.trim_end_matches('/');
        let trimmed_path = if trimmed_path.is_empty() {
            "/"
        } else {
            trimmed_path
        };
        url.set_path(trimmed_path);
    }
    Some(url.to_string())
}

/// 站点优先级（数值越小越靠前）：`pri_order` 非零时优先，否则回退 `site_order`。
#[must_use]
pub(crate) fn context_priority(context: &SearchContext) -> i64 {
    context
        .torrent_info
        .as_ref()
        .map(|torrent| {
            if torrent.pri_order != 0 {
                torrent.pri_order
            } else {
                torrent.site_order
            }
        })
        .unwrap_or(0)
}

/// 做种者数量。
#[must_use]
pub(crate) fn context_seeders(context: &SearchContext) -> u32 {
    context
        .torrent_info
        .as_ref()
        .map(|torrent| torrent.seeders)
        .unwrap_or(0)
}

/// 稳定兜底键，用于分数/优先级/做种数完全相同时的确定性决胜。
fn tie_key(context: &SearchContext) -> (String, String, String, String, String) {
    let torrent = context.torrent_info.as_ref();
    (
        torrent.and_then(|t| t.title.clone()).unwrap_or_default(),
        torrent
            .and_then(|t| t.site_name.clone())
            .unwrap_or_default(),
        torrent
            .and_then(|t| t.description.clone())
            .unwrap_or_default(),
        torrent
            .and_then(|t| t.enclosure.clone())
            .unwrap_or_default(),
        torrent.and_then(|t| t.page_url.clone()).unwrap_or_default(),
    )
}

/// 新候选是否优于已有候选：高分优先，其次低优先级数值、更多做种者，
/// 最后按稳定兜底键字典序取小者（与到达顺序无关）。
#[must_use]
pub(crate) fn is_better(candidate: &SearchContext, existing: &SearchContext) -> bool {
    if candidate.score != existing.score {
        return candidate.score > existing.score;
    }
    let candidate_priority = context_priority(candidate);
    let existing_priority = context_priority(existing);
    if candidate_priority != existing_priority {
        return candidate_priority < existing_priority;
    }
    let candidate_seeders = context_seeders(candidate);
    let existing_seeders = context_seeders(existing);
    if candidate_seeders != existing_seeders {
        return candidate_seeders > existing_seeders;
    }
    tie_key(candidate) < tie_key(existing)
}

/// 最终结果排序：分数降序、优先级升序、做种数降序、稳定键升序。
#[must_use]
pub(crate) fn result_order(left: &SearchContext, right: &SearchContext) -> Ordering {
    right
        .score
        .cmp(&left.score)
        .then_with(|| context_priority(left).cmp(&context_priority(right)))
        .then_with(|| context_seeders(right).cmp(&context_seeders(left)))
        .then_with(|| tie_key(left).cmp(&tie_key(right)))
}

/// 对同一批结果按去重键去重（保留更优者），返回去重后结果（保持首次出现顺序）
/// 与重复条数。
#[must_use]
pub(crate) fn dedup_contexts(contexts: Vec<SearchContext>) -> (Vec<SearchContext>, usize) {
    let mut deduped: Vec<SearchContext> = Vec::with_capacity(contexts.len());
    let mut index: HashMap<String, usize> = HashMap::with_capacity(contexts.len());
    let mut duplicates = 0usize;
    for context in contexts {
        let key = dedup_key(&context);
        match index.get(&key) {
            Some(&position) => {
                duplicates += 1;
                if is_better(&context, &deduped[position]) {
                    deduped[position] = context;
                }
            }
            None => {
                index.insert(key, deduped.len());
                deduped.push(context);
            }
        }
    }
    (deduped, duplicates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::types::{SearchContext, TorrentInfo};

    fn context(
        title: &str,
        enclosure: &str,
        size: u64,
        score: i64,
        pri: i64,
        seeders: u32,
    ) -> SearchContext {
        SearchContext {
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                enclosure: Some(enclosure.to_owned()),
                size,
                seeders,
                pri_order: pri,
                site_order: pri,
                site_name: Some("SiteA".to_owned()),
                page_url: Some("https://site-a.example/details.php?id=1".to_owned()),
                ..TorrentInfo::default()
            })),
            score,
            ..SearchContext::default()
        }
    }

    #[test]
    fn title_normalization_keeps_unicode_alphanumerics() {
        assert_eq!(
            normalize_title_for_match("  The.Matrix: 黑客帝国 (1999)!"),
            "thematrix黑客帝国1999"
        );
        assert_eq!(normalize_title_for_match("ＡＢＣ"), "ａｂｃ");
        assert_eq!(normalize_title_for_match("---"), "");
    }

    #[test]
    fn infohash_hex_and_base32_are_equivalent() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let base32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let hex_context = context(
            "Show",
            &format!("magnet:?xt=urn:btih:{hex}&dn=Show"),
            100,
            10,
            0,
            5,
        );
        let base32_context = context(
            "Show",
            &format!("magnet:?xt=urn:btih:{base32}&dn=Show"),
            100,
            10,
            0,
            5,
        );
        assert_eq!(dedup_key(&hex_context), format!("ih:{hex}"));
        assert_eq!(dedup_key(&base32_context), format!("ih:{hex}"));
        assert_eq!(dedup_key(&hex_context), dedup_key(&base32_context));
    }

    #[test]
    fn invalid_infohash_falls_back_to_normalized_url() {
        let short = context("Show", "magnet:?xt=urn:btih:notahash", 100, 10, 0, 5);
        assert!(dedup_key(&short).starts_with("url:"));
    }

    #[test]
    fn enclosure_url_is_normalized() {
        let first = context(
            "Show",
            "HTTPS://Site-A.Example:443/download.php?b=2&a=1#frag",
            100,
            10,
            0,
            5,
        );
        let second = context(
            "Show",
            "https://site-a.example/download.php?a=1&b=2",
            100,
            10,
            0,
            5,
        );
        assert_eq!(dedup_key(&first), dedup_key(&second));
        assert_eq!(
            dedup_key(&first),
            "url:https://site-a.example/download.php?a=1&b=2"
        );
    }

    #[test]
    fn fallback_key_uses_domain_title_and_size() {
        let one = context("The Matrix 1999", "", 100, 10, 0, 5);
        let two = context("the.matrix 1999!", "", 100, 10, 0, 5);
        let three = context("the.matrix 1999!", "", 101, 10, 0, 5);
        assert_eq!(dedup_key(&one), dedup_key(&two));
        assert_ne!(dedup_key(&one), dedup_key(&three));
        assert!(dedup_key(&one).starts_with("t:site-a.example|thematrix1999|100"));
    }

    #[test]
    fn dedup_keeps_higher_score_and_counts_duplicates() {
        let low = context(
            "Show",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            100,
            10,
            0,
            5,
        );
        let high = context(
            "Show",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            100,
            90,
            0,
            5,
        );
        let (deduped, duplicates) = dedup_contexts(vec![low, high]);
        assert_eq!(duplicates, 1);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].score, 90);
    }

    #[test]
    fn dedup_tie_breaks_on_priority_then_seeders_then_stable_key() {
        let same_magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let better_pri = context("Show", same_magnet, 100, 50, 1, 5);
        let worse_pri = context("Show", same_magnet, 100, 50, 2, 500);
        let (deduped, _) = dedup_contexts(vec![worse_pri, better_pri]);
        assert_eq!(context_priority(&deduped[0]), 1);

        let more_seeders = context("Show", same_magnet, 100, 50, 1, 99);
        let fewer_seeders = context("Show", same_magnet, 100, 50, 1, 2);
        let (deduped, _) = dedup_contexts(vec![fewer_seeders, more_seeders]);
        assert_eq!(context_seeders(&deduped[0]), 99);

        let alpha = context("Alpha", same_magnet, 100, 50, 1, 5);
        let beta = context("Beta", same_magnet, 100, 50, 1, 5);
        let (forward, _) = dedup_contexts(vec![alpha.clone(), beta.clone()]);
        let (reverse, _) = dedup_contexts(vec![beta, alpha]);
        assert_eq!(
            forward[0]
                .torrent_info
                .as_ref()
                .and_then(|t| t.title.clone()),
            Some("Alpha".to_owned())
        );
        assert_eq!(
            reverse[0]
                .torrent_info
                .as_ref()
                .and_then(|t| t.title.clone()),
            Some("Alpha".to_owned())
        );
    }

    #[test]
    fn zero_size_fallback_includes_page_url() {
        let mut first = context("Show 2024", "", 0, 10, 0, 5);
        let mut second = context("Show 2024", "", 0, 10, 0, 5);
        if let Some(torrent) = first.torrent_info.as_mut() {
            torrent.page_url = Some("https://site-a.example/details.php?id=1".to_owned());
        }
        if let Some(torrent) = second.torrent_info.as_mut() {
            torrent.page_url = Some("https://site-a.example/details.php?id=2".to_owned());
        }
        assert_ne!(dedup_key(&first), dedup_key(&second));
        if let Some(torrent) = second.torrent_info.as_mut() {
            torrent.page_url = Some("https://site-a.example/details.php?id=1".to_owned());
        }
        assert_eq!(dedup_key(&first), dedup_key(&second));
        assert!(dedup_key(&first).ends_with("|https://site-a.example/details.php?id=1"));
    }

    #[test]
    fn zero_size_fallback_uses_description_without_page_url() {
        let mut first = context("Show 2024", "", 0, 10, 0, 5);
        let mut second = context("Show 2024", "", 0, 10, 0, 5);
        if let Some(torrent) = first.torrent_info.as_mut() {
            torrent.page_url = None;
            torrent.description = Some("1080p WEB-DL".to_owned());
        }
        if let Some(torrent) = second.torrent_info.as_mut() {
            torrent.page_url = None;
            torrent.description = Some("2160p BluRay".to_owned());
        }
        assert_ne!(dedup_key(&first), dedup_key(&second));
        if let Some(torrent) = second.torrent_info.as_mut() {
            torrent.description = Some("1080p WEB-DL".to_owned());
        }
        assert_eq!(dedup_key(&first), dedup_key(&second));
    }

    #[test]
    fn result_order_is_deterministic_regardless_of_input_order() {
        let mut items = vec![
            context("B", "https://s.example/b", 1, 50, 1, 5),
            context("A", "https://s.example/a", 1, 50, 1, 5),
            context("C", "https://s.example/c", 1, 80, 2, 1),
            context("D", "https://s.example/d", 1, 50, 0, 1),
        ];
        let mut reversed = items.clone();
        reversed.reverse();
        items.sort_by(result_order);
        reversed.sort_by(result_order);
        let left: Vec<_> = items
            .iter()
            .map(|c| c.torrent_info.as_ref().and_then(|t| t.title.clone()))
            .collect();
        let right: Vec<_> = reversed
            .iter()
            .map(|c| c.torrent_info.as_ref().and_then(|t| t.title.clone()))
            .collect();
        assert_eq!(left, right);
        assert_eq!(
            left,
            vec![
                Some("C".to_owned()),
                Some("D".to_owned()),
                Some("A".to_owned()),
                Some("B".to_owned())
            ]
        );
    }
}
