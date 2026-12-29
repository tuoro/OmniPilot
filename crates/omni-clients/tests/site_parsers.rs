//! 站点解析器（NexusPHP / RSS / JSON）与 SiteIndexer 的集成测试。

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use omni_clients::site_indexer::{
    MAX_TORRENTS_PER_SITE_PAGE, SiteIndexer, SiteTestResult, parse_feed_xml, parse_json_torrents,
    parse_json_torrents_streaming, parse_nexusphp_html, parse_size_bytes,
};
use omni_clients::{ClientError, HttpClient};
use omni_storage::{CredentialVault, Database, NewSite, SiteRecord, SiteRepo, SiteStatisticRepo};
use serde_json::{Value, json};
use support::{MockResponse, MockServer, TempDir};
use url::Url;

fn base(raw: &str) -> Url {
    Url::parse(raw).expect("test base url parses")
}

const NEXUSPHP_HTML: &str = r#"<!DOCTYPE html>
<html><head><title>Torrents</title></head><body>
<table class="torrents" id="torrenttable">
  <thead><tr class="colhead"><th>Type</th><th>Name</th><th>Size</th></tr></thead>
  <tbody>
    <tr class="colhead"><td>Type</td><td>Name</td><td>Size</td><td>S</td><td>L</td><td>C</td><td>Time</td></tr>
    <tr>
      <td class="rowfollow"><input type="checkbox" name="id[]" value="42"/></td>
      <td class="rowfollow"><a href="?cat=401">Movies</a></td>
      <td class="rowfollow">
        <a href="details.php?id=42&amp;hit=1" title="Big Movie 2024 1080p">Big Movie 2024 1080p</a>
        <span class="subtitle">A grand subtitle</span>
        <img class="pro_2up50pctdown" alt="2x 50%" src="pic/promo.png"/>
        <span class="hitandrun">H&amp;R</span>
        <a href="https://www.imdb.com/title/tt1234567/">IMDb</a>
        <span class="tags"><a href="?tag=action">Action</a><a href="?tag=scifi">Sci-Fi</a></span>
      </td>
      <td class="rowfollow"><a href="download.php?id=42">Download</a></td>
      <td class="rowfollow">1.5 GB</td>
      <td class="rowfollow">12</td>
      <td class="rowfollow">3</td>
      <td class="rowfollow">45</td>
      <td class="rowfollow">2024-05-01 10:00:00</td>
    </tr>
    <tr>
      <td class="rowfollow"></td>
      <td class="rowfollow"><a href="details.php?id=43" title="Magnet Movie">Magnet Movie</a></td>
      <td class="rowfollow"><a href="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=Magnet+Movie">Magnet</a></td>
      <td class="rowfollow">700 MiB</td>
      <td class="rowfollow"><span class="seeders">7</span></td>
      <td class="rowfollow"><span class="leechers">2</span></td>
      <td class="rowfollow"><span class="grabs">9</span></td>
      <td class="rowfollow"><span class="time" title="2024-04-30 08:00:00">1 day ago</span></td>
      <td class="rowfollow"><img class="pro_free" alt="Free"/></td>
    </tr>
  </tbody>
</table>
<div class="pagination"><a href="?page=2">2</a></div>
</body></html>"#;

#[test]
fn nexusphp_html_parses_standard_rows() {
    let page = parse_nexusphp_html(NEXUSPHP_HTML, &base("https://tracker.test/"), None)
        .expect("nexusphp html parses");
    assert_eq!(page.items.len(), 2);
    assert!(!page.truncated);
    assert!(page.can_continue, "pagination link should allow continuing");
    assert_eq!(page.page, 0);

    let first = &page.items[0];
    assert_eq!(first.title, "Big Movie 2024 1080p");
    assert_eq!(first.description, "A grand subtitle");
    assert_eq!(
        first.enclosure.as_deref(),
        Some("https://tracker.test/download.php?id=42")
    );
    assert_eq!(
        first.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=42&hit=1")
    );
    assert_eq!(first.size, 1_500_000_000);
    assert_eq!(first.seeders, 12);
    assert_eq!(first.peers, 3);
    assert_eq!(first.grabs, 45);
    assert_eq!(first.pubdate.as_deref(), Some("2024-05-01 10:00:00"));
    assert_eq!(first.downloadvolumefactor, Some(0.5));
    assert_eq!(first.uploadvolumefactor, Some(2.0));
    assert_eq!(first.volume_factor.as_deref(), Some("2x50%"));
    assert!(first.hit_and_run);
    assert_eq!(first.imdbid.as_deref(), Some("tt1234567"));
    assert_eq!(first.labels, vec!["Movies", "Action", "Sci-Fi"]);

    let second = &page.items[1];
    assert_eq!(second.title, "Magnet Movie");
    assert_eq!(second.description, "");
    assert_eq!(
        second.enclosure.as_deref(),
        Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Magnet+Movie")
    );
    assert_eq!(
        second.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=43")
    );
    assert_eq!(second.size, 700 * 1024 * 1024);
    assert_eq!(second.seeders, 7);
    assert_eq!(second.peers, 2);
    assert_eq!(second.grabs, 9);
    assert_eq!(second.pubdate.as_deref(), Some("2024-04-30 08:00:00"));
    assert_eq!(second.downloadvolumefactor, Some(0.0));
    assert_eq!(second.uploadvolumefactor, Some(1.0));
    assert_eq!(second.volume_factor.as_deref(), Some("Free"));
    assert!(!second.hit_and_run);
    assert_eq!(second.imdbid, None);
    assert!(second.labels.is_empty());
}

#[test]
fn nexusphp_promo_tokens_map_to_volume_factors() {
    let cases = [
        ("2xFree", 0.0, 2.0, "2xFree"),
        ("Free", 0.0, 1.0, "Free"),
        ("50%", 0.5, 1.0, "50%"),
        ("30%", 0.3, 1.0, "30%"),
        ("2xUp", 1.0, 2.0, "2xUp"),
    ];
    for (promo, download, upload, volume) in cases {
        let html = format!(
            "<table class=\"torrents\"><tbody><tr><td><a href=\"details.php?id=1\">Promo Row</a><img class=\"promo\" alt=\"{promo}\"/></td><td>1 GB</td><td>1</td><td>2</td><td>3</td></tr></tbody></table>"
        );
        let page = parse_nexusphp_html(&html, &base("https://tracker.test/"), None)
            .expect("promo page parses");
        assert_eq!(page.items.len(), 1);
        let item = &page.items[0];
        assert_eq!(item.downloadvolumefactor, Some(download), "promo {promo}");
        assert_eq!(item.uploadvolumefactor, Some(upload), "promo {promo}");
        assert_eq!(item.volume_factor.as_deref(), Some(volume), "promo {promo}");
    }
}

const CUSTOM_HTML: &str = r#"<div class="result">
  <h3><a href="/t/7">Custom Title</a></h3>
  <p class="blurb">Custom description</p>
  <a class="grab" href="/get/7">Grab</a>
  <span class="bytes">2.5 GiB</span>
  <i class="s">11</i><i class="l">4</i><i class="g">6</i>
  <em class="when">2024-06-01</em>
  <b class="badge">2xUp</b>
  <span class="lbl">Tag One</span><span class="lbl">Tag Two</span>
  <a class="imdb" href="https://www.imdb.com/title/tt7654321/">imdb</a>
</div>"#;

#[test]
fn nexusphp_custom_selectors_override_defaults() {
    let note = json!({"selectors": {
        "row": "div.result",
        "title": "h3 a",
        "description": "p.blurb",
        "enclosure": "a.grab",
        "page_url": "h3 a",
        "size": "span.bytes",
        "seeders": "i.s",
        "peers": "i.l",
        "grabs": "i.g",
        "pubdate": "em.when",
        "promo": "b.badge",
        "labels": "span.lbl",
        "imdb": "a.imdb"
    }});
    let page = parse_nexusphp_html(CUSTOM_HTML, &base("https://tracker.test/"), Some(&note))
        .expect("custom selector page parses");
    assert_eq!(page.items.len(), 1);
    assert!(!page.can_continue);
    let item = &page.items[0];
    assert_eq!(item.title, "Custom Title");
    assert_eq!(item.description, "Custom description");
    assert_eq!(
        item.enclosure.as_deref(),
        Some("https://tracker.test/get/7")
    );
    assert_eq!(item.page_url.as_deref(), Some("https://tracker.test/t/7"));
    assert_eq!(item.size, 2_684_354_560);
    assert_eq!(item.seeders, 11);
    assert_eq!(item.peers, 4);
    assert_eq!(item.grabs, 6);
    assert_eq!(item.pubdate.as_deref(), Some("2024-06-01"));
    assert_eq!(item.downloadvolumefactor, Some(1.0));
    assert_eq!(item.uploadvolumefactor, Some(2.0));
    assert_eq!(item.volume_factor.as_deref(), Some("2xUp"));
    assert_eq!(item.labels, vec!["Tag One", "Tag Two"]);
    assert_eq!(item.imdbid.as_deref(), Some("tt7654321"));
    assert!(!item.hit_and_run);
}

#[test]
fn nexusphp_invalid_custom_selector_is_an_error_not_a_panic() {
    let note = json!({"selectors": {"row": "div["}});
    let error = parse_nexusphp_html("<html></html>", &base("https://tracker.test/"), Some(&note))
        .expect_err("invalid selector must error");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
}

#[test]
fn nexusphp_malformed_html_is_tolerated() {
    let page = parse_nexusphp_html("", &base("https://tracker.test/"), None)
        .expect("empty html is tolerated");
    assert!(page.items.is_empty());
    assert!(!page.truncated);
    let page = parse_nexusphp_html(
        "<html><body><table class='torrents'><tr><td><a href='details.php?id=1'>Unclosed",
        &base("https://tracker.test/"),
        None,
    )
    .expect("unclosed html is tolerated");
    assert!(page.items.len() <= 1);
    let page = parse_nexusphp_html("not html at all <<<", &base("https://tracker.test/"), None)
        .expect("non-html text is tolerated");
    assert!(page.items.is_empty());
}

const DANGEROUS_HTML: &str = r#"<table class="torrents"><tbody>
<tr><td><a href="javascript:details.php?id=1">JS Row</a></td><td><a href="file:///download.php?id=1">DL</a></td><td>1 GB</td></tr>
<tr><td><a href="https://user@tracker.test/details.php?id=2">Userinfo Row</a></td><td><a href="//user@tracker.test/download.php?id=2">DL</a></td><td>1 GB</td></tr>
<tr><td><a href="https://evil.example/details.php?id=3">Offhost Row</a></td><td><a href="https://evil.example/download.php?id=3">DL</a></td><td>1 GB</td></tr>
<tr><td><a href="details.php?id=4&#10;x">Control Row</a></td><td><a href="download.php?id=4&#10;x">DL</a></td><td>1 GB</td></tr>
<tr><td><a href="details.php?id=5">Valid Row</a></td><td><a href="magnet:?xt=urn:sha1:abc">bad magnet</a></td><td>1 GB</td></tr>
<tr><td><a href="details.php?id=6">Magnet Row</a></td><td><a href="magnet:?xt=urn:btih:abcdefabcdefabcdefabcdefabcdefabcdefabcd">good magnet</a></td><td>1 GB</td></tr>
<tr><td><a href="details.php?id=7">Download Row</a></td><td><a href="download.php?id=7">DL</a></td><td>1 GB</td></tr>
<tr><td><a href="details.php?id=8">Script Enclosure Row</a></td><td><a href="javascript:alert(1)">script</a></td><td>1 GB</td></tr>
</tbody></table>"#;

#[test]
fn nexusphp_rejects_dangerous_links_and_accepts_magnets() {
    let page = parse_nexusphp_html(DANGEROUS_HTML, &base("https://tracker.test/"), None)
        .expect("dangerous links do not abort parsing");
    assert_eq!(page.items.len(), 8);
    let by_title = |title: &str| {
        page.items
            .iter()
            .find(|item| item.title == title)
            .unwrap_or_else(|| panic!("missing row {title}"))
    };
    for title in ["JS Row", "Userinfo Row", "Offhost Row", "Control Row"] {
        let item = by_title(title);
        assert!(item.page_url.is_none(), "{title} page_url must be rejected");
        assert!(
            item.enclosure.is_none(),
            "{title} enclosure must be rejected"
        );
    }
    let valid = by_title("Valid Row");
    assert_eq!(
        valid.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=5")
    );
    assert!(valid.enclosure.is_none(), "invalid magnet must be rejected");
    let magnet = by_title("Magnet Row");
    assert_eq!(
        magnet.enclosure.as_deref(),
        Some("magnet:?xt=urn:btih:abcdefabcdefabcdefabcdefabcdefabcdefabcd")
    );
    let download = by_title("Download Row");
    assert_eq!(
        download.enclosure.as_deref(),
        Some("https://tracker.test/download.php?id=7")
    );
    let script = by_title("Script Enclosure Row");
    assert!(script.enclosure.is_none());
}

#[test]
fn nexusphp_caps_rows_at_the_limit_and_sets_truncated() {
    let mut html = String::from("<table class=\"torrents\"><tbody>");
    for index in 0..=MAX_TORRENTS_PER_SITE_PAGE {
        html.push_str(&format!(
            "<tr><td><a href=\"details.php?id={index}\">Title {index}</a></td><td><a href=\"download.php?id={index}\">DL</a></td><td>1 GB</td><td>1</td><td>2</td><td>3</td></tr>"
        ));
    }
    html.push_str("</tbody></table>");
    let page = parse_nexusphp_html(&html, &base("https://tracker.test/"), None)
        .expect("large page parses");
    assert_eq!(page.items.len(), MAX_TORRENTS_PER_SITE_PAGE);
    assert!(page.truncated);
    assert!(page.can_continue);
    assert_eq!(page.items[0].title, "Title 0");
    assert_eq!(
        page.items[MAX_TORRENTS_PER_SITE_PAGE - 1].title,
        format!("Title {}", MAX_TORRENTS_PER_SITE_PAGE - 1)
    );
}

#[test]
fn size_parser_supports_decimal_and_binary_units() {
    let cases: &[(&str, Option<u64>)] = &[
        ("512 B", Some(512)),
        ("1 KB", Some(1_000)),
        ("1 KiB", Some(1024)),
        ("1 MB", Some(1_000_000)),
        ("1 MiB", Some(1_048_576)),
        ("1 GB", Some(1_000_000_000)),
        ("1 GiB", Some(1_073_741_824)),
        ("1 TB", Some(1_000_000_000_000)),
        ("1 TiB", Some(1_099_511_627_776)),
        ("1.5 GB", Some(1_500_000_000)),
        ("2.5GiB", Some(2_684_354_560)),
        ("1,234 MB", Some(1_234_000_000)),
        ("Size: 700 MiB", Some(734_003_200)),
        ("700 mib", Some(734_003_200)),
        ("", None),
        ("abc", None),
        ("1080p", None),
        ("1.5", None),
        ("1.5 XB", None),
        ("Movie.2024.1080p", None),
    ];
    for (raw, expected) in cases {
        assert_eq!(parse_size_bytes(raw), *expected, "raw size: {raw:?}");
    }
}

const TORZNAB_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed" xmlns:atom="http://www.w3.org/2005/Atom">
  <channel>
    <title>Test Tracker</title>
    <atom:link href="https://tracker.test/rss" rel="self" type="application/rss+xml"/>
    <item>
      <title>Torznab Movie 2024 1080p</title>
      <description><![CDATA[<p>Size: 1.5 GB</p><p>A &amp; B description</p>]]></description>
      <link>https://tracker.test/details.php?id=1</link>
      <enclosure url="https://tracker.test/download.php?id=1" length="1610612736" type="application/x-bittorrent"/>
      <pubDate>Wed, 01 May 2024 10:00:00 +0000</pubDate>
      <category>Movies</category>
      <category>HD</category>
      <torznab:attr name="seeders" value="12"/>
      <torznab:attr name="peers" value="3"/>
      <torznab:attr name="leechers" value="3"/>
      <torznab:attr name="size" value="1610612736"/>
      <torznab:attr name="downloadvolumefactor" value="0"/>
      <torznab:attr name="uploadvolumefactor" value="2"/>
      <torznab:attr name="imdb" value="tt1234567"/>
      <torznab:attr name="grabs" value="45"/>
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:abcdefabcdefabcdefabcdefabcdefabcdefabcd"/>
      <torznab:attr name="volume_factor" value="2xFree"/>
      <torznab:attr name="hitandrun" value="1"/>
    </item>
    <item>
      <title>Magnet Only Item</title>
      <description><![CDATA[<p>Size: 2.5 GiB</p><span class="pro_free">Free</span><a href="https://www.imdb.com/title/tt7654321/">imdb</a>]]></description>
      <link>details.php?id=2</link>
      <torznab:attr name="seeders" value="5"/>
      <torznab:attr name="peers" value="1"/>
      <torznab:attr name="grabs" value="2"/>
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"/>
    </item>
  </channel>
</rss>"#;

#[test]
fn torznab_feed_parses_all_attributes() {
    let page = parse_feed_xml(TORZNAB_XML.as_bytes(), &base("https://tracker.test/"))
        .expect("torznab xml parses");
    assert_eq!(page.items.len(), 2);
    assert!(!page.truncated);
    assert!(!page.can_continue);

    let first = &page.items[0];
    assert_eq!(first.title, "Torznab Movie 2024 1080p");
    assert_eq!(first.description, "Size: 1.5 GB A & B description");
    assert_eq!(
        first.enclosure.as_deref(),
        Some("https://tracker.test/download.php?id=1")
    );
    assert_eq!(
        first.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=1")
    );
    assert_eq!(first.size, 1_610_612_736);
    assert_eq!(first.seeders, 12);
    assert_eq!(first.peers, 3);
    assert_eq!(first.grabs, 45);
    assert_eq!(
        first.pubdate.as_deref(),
        Some("Wed, 01 May 2024 10:00:00 +0000")
    );
    assert_eq!(first.downloadvolumefactor, Some(0.0));
    assert_eq!(first.uploadvolumefactor, Some(2.0));
    assert_eq!(first.volume_factor.as_deref(), Some("2xFree"));
    assert_eq!(first.imdbid.as_deref(), Some("tt1234567"));
    assert!(first.hit_and_run);
    assert_eq!(first.labels, vec!["Movies", "HD"]);

    let second = &page.items[1];
    assert_eq!(second.title, "Magnet Only Item");
    assert_eq!(
        second.enclosure.as_deref(),
        Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(
        second.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=2")
    );
    assert_eq!(second.size, 2_684_354_560);
    assert_eq!(second.seeders, 5);
    assert_eq!(second.peers, 1);
    assert_eq!(second.grabs, 2);
    assert_eq!(second.downloadvolumefactor, Some(0.0));
    assert_eq!(second.uploadvolumefactor, Some(1.0));
    assert_eq!(second.volume_factor.as_deref(), Some("Free"));
    assert_eq!(second.imdbid.as_deref(), Some("tt7654321"));
    assert!(!second.hit_and_run);
    assert!(second.labels.is_empty());
}

const ATOM_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <title>Atom Tracker</title>
  <entry>
    <title>Atom Movie 2024</title>
    <id>tag:tracker.test,2024:2</id>
    <link rel="alternate" href="details.php?id=2"/>
    <link rel="enclosure" href="download.php?id=2" length="1048576" type="application/x-bittorrent"/>
    <summary>Atom summary text</summary>
    <published>2024-05-02T10:00:00Z</published>
    <updated>2024-05-03T10:00:00Z</updated>
    <category term="Movies"/>
    <category term="4K"/>
    <torznab:attr name="seeders" value="8"/>
    <torznab:attr name="peers" value="2"/>
    <torznab:attr name="grabs" value="5"/>
    <torznab:attr name="downloadvolumefactor" value="0.5"/>
    <torznab:attr name="uploadvolumefactor" value="1.5"/>
    <torznab:attr name="imdb" value="tt2222222"/>
  </entry>
</feed>"#;

#[test]
fn atom_feed_parses_entries() {
    let page = parse_feed_xml(ATOM_XML.as_bytes(), &base("https://tracker.test/"))
        .expect("atom xml parses");
    assert_eq!(page.items.len(), 1);
    let item = &page.items[0];
    assert_eq!(item.title, "Atom Movie 2024");
    assert_eq!(item.description, "Atom summary text");
    assert_eq!(
        item.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=2")
    );
    assert_eq!(
        item.enclosure.as_deref(),
        Some("https://tracker.test/download.php?id=2")
    );
    assert_eq!(item.size, 1_048_576);
    assert_eq!(item.pubdate.as_deref(), Some("2024-05-02T10:00:00Z"));
    assert_eq!(item.labels, vec!["Movies", "4K"]);
    assert_eq!(item.seeders, 8);
    assert_eq!(item.peers, 2);
    assert_eq!(item.grabs, 5);
    assert_eq!(item.downloadvolumefactor, Some(0.5));
    assert_eq!(item.uploadvolumefactor, Some(1.5));
    assert_eq!(item.volume_factor.as_deref(), Some("1.5x50%"));
    assert_eq!(item.imdbid.as_deref(), Some("tt2222222"));
}

#[test]
fn feed_caps_items_at_the_limit_and_sets_truncated() {
    let mut xml =
        String::from("<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Cap</title>");
    for index in 0..=MAX_TORRENTS_PER_SITE_PAGE {
        xml.push_str(&format!(
            "<item><title>Item {index}</title><link>details.php?id={index}</link></item>"
        ));
    }
    xml.push_str("</channel></rss>");
    let page =
        parse_feed_xml(xml.as_bytes(), &base("https://tracker.test/")).expect("large feed parses");
    assert_eq!(page.items.len(), MAX_TORRENTS_PER_SITE_PAGE);
    assert!(page.truncated);
    assert!(page.can_continue);
    assert_eq!(page.items[0].title, "Item 0");
    assert_eq!(
        page.items[MAX_TORRENTS_PER_SITE_PAGE - 1].title,
        format!("Item {}", MAX_TORRENTS_PER_SITE_PAGE - 1)
    );
}

#[test]
fn feed_malformed_xml_returns_errors_without_panicking() {
    let base = base("https://tracker.test/");
    for raw in [
        "<rss><channel><item><title>x</title></channel></rss>",
        "not xml at all",
        "<html><body>hi</body></html>",
        "",
        "<rss><channel><item><title>a &bogus; b</title></item></channel></rss>",
    ] {
        let result = parse_feed_xml(raw.as_bytes(), &base);
        assert!(
            matches!(result, Err(ClientError::InvalidResponse(_))),
            "expected invalid response for {raw:?}, got {result:?}"
        );
    }
    let empty = parse_feed_xml(b"<rss><channel></channel></rss>", &base)
        .expect("empty but valid feed is ok");
    assert!(empty.items.is_empty());
}

fn unit3d_json() -> Value {
    json!({
        "data": [
            {
                "id": 101,
                "type": "torrents",
                "attributes": {
                    "name": "Unit3D Movie 2024 2160p",
                    "description": "Unit3D description",
                    "size": 1_610_612_736_u64,
                    "seeders": 10,
                    "leechers": 2,
                    "completed": 7,
                    "created_at": "2024-05-01T10:00:00Z",
                    "freeleech": true,
                    "doubleup": true,
                    "imdb": "tt1234567",
                    "category": {"name": "Movies"},
                    "info_hash": "0123456789abcdef0123456789abcdef01234567"
                },
                "links": {
                    "download_link": "https://tracker.test/download/101",
                    "details_link": "https://tracker.test/torrents/101"
                }
            },
            {
                "id": 102,
                "attributes": {
                    "name": "Unit3D Second",
                    "description": null,
                    "size": "2.5 GiB",
                    "seeders": "4",
                    "leechers": 1,
                    "completed": 0,
                    "created_at": "2024-05-02T10:00:00Z",
                    "freeleech": false,
                    "doubleup": false,
                    "download_link": "download/102",
                    "details_link": "/torrents/102",
                    "tags": ["Action", "Sci-Fi"],
                    "category": {"attributes": {"name": "TV"}}
                }
            },
            {
                "id": 103,
                "attributes": {
                    "name": "Unit3D Nested Links",
                    "size": 1000,
                    "seeders": 1,
                    "leechers": 0,
                    "completed": 0,
                    "links": {
                        "download_link": "https://tracker.test/download/103",
                        "details_link": "https://tracker.test/torrents/103"
                    }
                }
            }
        ],
        "meta": {"current_page": 1, "last_page": 3}
    })
}

#[test]
fn unit3d_json_parses_attributes_and_links() {
    let value = unit3d_json();
    let page = parse_json_torrents(&value, &base("https://tracker.test/"), None)
        .expect("unit3d json parses");
    assert_eq!(page.items.len(), 3);
    assert!(page.can_continue);
    assert!(!page.truncated);

    let first = &page.items[0];
    assert_eq!(first.title, "Unit3D Movie 2024 2160p");
    assert_eq!(first.description, "Unit3D description");
    assert_eq!(
        first.enclosure.as_deref(),
        Some("https://tracker.test/download/101")
    );
    assert_eq!(
        first.page_url.as_deref(),
        Some("https://tracker.test/torrents/101")
    );
    assert_eq!(first.size, 1_610_612_736);
    assert_eq!(first.seeders, 10);
    assert_eq!(first.peers, 2);
    assert_eq!(first.grabs, 7);
    assert_eq!(first.pubdate.as_deref(), Some("2024-05-01T10:00:00Z"));
    assert_eq!(first.downloadvolumefactor, Some(0.0));
    assert_eq!(first.uploadvolumefactor, Some(2.0));
    assert_eq!(first.volume_factor.as_deref(), Some("2xFree"));
    assert_eq!(first.imdbid.as_deref(), Some("tt1234567"));
    assert_eq!(first.labels, vec!["Movies"]);
    assert!(!first.hit_and_run);

    let second = &page.items[1];
    assert_eq!(second.title, "Unit3D Second");
    assert_eq!(second.description, "");
    assert_eq!(
        second.enclosure.as_deref(),
        Some("https://tracker.test/download/102")
    );
    assert_eq!(
        second.page_url.as_deref(),
        Some("https://tracker.test/torrents/102")
    );
    assert_eq!(second.size, 2_684_354_560);
    assert_eq!(second.seeders, 4);
    assert_eq!(second.peers, 1);
    assert_eq!(second.grabs, 0);
    assert_eq!(second.downloadvolumefactor, None);
    assert_eq!(second.uploadvolumefactor, None);
    assert_eq!(second.volume_factor, None);
    assert_eq!(second.labels, vec!["TV", "Action", "Sci-Fi"]);

    let third = &page.items[2];
    assert_eq!(third.title, "Unit3D Nested Links");
    assert_eq!(
        third.enclosure.as_deref(),
        Some("https://tracker.test/download/103")
    );
    assert_eq!(
        third.page_url.as_deref(),
        Some("https://tracker.test/torrents/103")
    );
    assert_eq!(third.size, 1000);
}

fn gazelle_json() -> Value {
    json!({
        "status": "success",
        "response": {
            "currentPage": 1,
            "pages": 2,
            "results": [
                {
                    "groupId": 11,
                    "groupName": "Artist - Album",
                    "categoryName": "Music",
                    "tags": ["rock", "2024"],
                    "groupLink": "torrents.php?id=11",
                    "torrents": [
                        {
                            "id": 111,
                            "size": 123_456_789,
                            "seeders": 5,
                            "leechers": 2,
                            "snatched": 9,
                            "download": "torrents.php?action=download&id=111",
                            "uploadTime": "2024-05-01 10:00:00",
                            "isFreeleech": true,
                            "isDoubleUp": false
                        },
                        {
                            "id": 112,
                            "size": 987_654_321,
                            "seeders": 1,
                            "leechers": 4,
                            "snatched": 2,
                            "download": "torrents.php?action=download&id=112",
                            "uploadTime": "2024-05-02 10:00:00",
                            "isFreeleech": false,
                            "isDoubleUp": true
                        }
                    ]
                }
            ]
        }
    })
}

#[test]
fn gazelle_json_flattens_torrents() {
    let value = gazelle_json();
    let page = parse_json_torrents(&value, &base("https://tracker.test/"), None)
        .expect("gazelle json parses");
    assert_eq!(page.items.len(), 2);
    assert!(page.can_continue, "pages 2 > currentPage 1");
    let first = &page.items[0];
    assert_eq!(first.title, "Artist - Album");
    assert_eq!(
        first.enclosure.as_deref(),
        Some("https://tracker.test/torrents.php?action=download&id=111")
    );
    assert_eq!(
        first.page_url.as_deref(),
        Some("https://tracker.test/torrents.php?id=11")
    );
    assert_eq!(first.size, 123_456_789);
    assert_eq!(first.seeders, 5);
    assert_eq!(first.peers, 2);
    assert_eq!(first.grabs, 9);
    assert_eq!(first.pubdate.as_deref(), Some("2024-05-01 10:00:00"));
    assert_eq!(first.downloadvolumefactor, Some(0.0));
    assert_eq!(first.uploadvolumefactor, Some(1.0));
    assert_eq!(first.volume_factor.as_deref(), Some("Free"));
    assert_eq!(first.labels, vec!["Music", "rock", "2024"]);

    let second = &page.items[1];
    assert_eq!(second.title, "Artist - Album");
    assert_eq!(second.size, 987_654_321);
    assert_eq!(second.seeders, 1);
    assert_eq!(second.peers, 4);
    assert_eq!(second.grabs, 2);
    assert_eq!(second.downloadvolumefactor, Some(1.0));
    assert_eq!(second.uploadvolumefactor, Some(2.0));
    assert_eq!(second.volume_factor.as_deref(), Some("2xUp"));
}

#[test]
fn gazelle_results_can_be_at_the_root() {
    let value = json!({
        "results": [
            {
                "groupName": "Root Result",
                "torrents": [
                    {"size": 1, "seeders": 1, "leechers": 1, "snatched": 1, "download": "download.php?id=1"}
                ]
            }
        ]
    });
    let page = parse_json_torrents(&value, &base("https://tracker.test/"), None)
        .expect("root results json parses");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].title, "Root Result");
    assert!(!page.can_continue);
}

fn custom_mapping_json() -> (Value, Value) {
    let value = json!({
        "payload": {
            "rows": [
                {
                    "headline": "Custom Mapped Torrent",
                    "sub": "Custom mapped description",
                    "dl": "magnet:?xt=urn:btih:fedcbafedcbafedcbafedcbafedcbafedcbafedc",
                    "page": "details.php?id=55",
                    "bytes": "2.5 GiB",
                    "seeds": "8",
                    "leeches": 3,
                    "snatch": 4,
                    "when": "2024-06-01 12:00:00",
                    "up": "2",
                    "down": "0.5",
                    "imdb": "1234567",
                    "tags": ["Custom", "Mapped"],
                    "hr": true
                }
            ]
        }
    });
    let note = json!({"mapping": {
        "items_path": "payload.rows",
        "title": "headline",
        "description": "sub",
        "enclosure": "dl",
        "page_url": "page",
        "size": "bytes",
        "seeders": "seeds",
        "peers": "leeches",
        "grabs": "snatch",
        "pubdate": "when",
        "uploadvolumefactor": "up",
        "downloadvolumefactor": "down",
        "imdb": "imdb",
        "labels": "tags",
        "hit_and_run": "hr"
    }});
    (value, note)
}

#[test]
fn json_custom_mapping_overrides_auto_detection() {
    let (value, note) = custom_mapping_json();
    let page = parse_json_torrents(&value, &base("https://tracker.test/"), Some(&note))
        .expect("custom mapping json parses");
    assert_eq!(page.items.len(), 1);
    let item = &page.items[0];
    assert_eq!(item.title, "Custom Mapped Torrent");
    assert_eq!(item.description, "Custom mapped description");
    assert_eq!(
        item.enclosure.as_deref(),
        Some("magnet:?xt=urn:btih:fedcbafedcbafedcbafedcbafedcbafedcbafedc")
    );
    assert_eq!(
        item.page_url.as_deref(),
        Some("https://tracker.test/details.php?id=55")
    );
    assert_eq!(item.size, 2_684_354_560);
    assert_eq!(item.seeders, 8);
    assert_eq!(item.peers, 3);
    assert_eq!(item.grabs, 4);
    assert_eq!(item.pubdate.as_deref(), Some("2024-06-01 12:00:00"));
    assert_eq!(item.uploadvolumefactor, Some(2.0));
    assert_eq!(item.downloadvolumefactor, Some(0.5));
    assert_eq!(item.volume_factor.as_deref(), Some("2x50%"));
    assert_eq!(item.imdbid.as_deref(), Some("tt1234567"));
    assert_eq!(item.labels, vec!["Custom", "Mapped"]);
    assert!(item.hit_and_run);
}

#[test]
fn json_custom_mapping_reports_bad_items_path() {
    let (value, mut note) = custom_mapping_json();
    note["mapping"]["items_path"] = json!("payload");
    let error = parse_json_torrents(&value, &base("https://tracker.test/"), Some(&note))
        .expect_err("non-array items_path must error");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
    note["mapping"]["items_path"] = json!("payload.missing");
    let error = parse_json_torrents(&value, &base("https://tracker.test/"), Some(&note))
        .expect_err("missing items_path must error");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
}

#[test]
fn json_tolerates_wrong_types_and_missing_fields() {
    let weird = json!({
        "data": [
            {
                "attributes": {
                    "name": "Weird Item",
                    "description": 42,
                    "size": "not-a-size",
                    "seeders": {"x": 1},
                    "leechers": [1, 2],
                    "completed": null,
                    "freeleech": "maybe",
                    "doubleup": null,
                    "download_link": 123,
                    "details_link": {"bad": true},
                    "imdb": ["tt1234567"],
                    "category": null,
                    "tags": "A,B"
                }
            },
            {"attributes": null},
            "not-an-object",
            {"attributes": {"name": "After Junk", "size": 5, "seeders": 1}}
        ]
    });
    let page = parse_json_torrents(&weird, &base("https://tracker.test/"), None)
        .expect("wrong types are tolerated");
    assert_eq!(page.items.len(), 2);
    let first = &page.items[0];
    assert_eq!(first.title, "Weird Item");
    assert_eq!(first.size, 0);
    assert_eq!(first.seeders, 0);
    assert_eq!(first.peers, 0);
    assert_eq!(first.grabs, 0);
    assert_eq!(first.downloadvolumefactor, None);
    assert_eq!(first.uploadvolumefactor, None);
    assert_eq!(first.imdbid, None);
    assert_eq!(first.labels, vec!["A", "B"]);
    let second = &page.items[1];
    assert_eq!(second.title, "After Junk");
    assert_eq!(second.size, 5);
    assert_eq!(second.seeders, 1);

    let error = parse_json_torrents(
        &json!({"unexpected": true}),
        &base("https://tracker.test/"),
        None,
    )
    .expect_err("unrecognized json shape must error");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
    let empty = parse_json_torrents(&json!({"data": []}), &base("https://tracker.test/"), None)
        .expect("empty data array is ok");
    assert!(empty.items.is_empty());
    let root_empty = parse_json_torrents(&json!([]), &base("https://tracker.test/"), None)
        .expect("empty root array is ok");
    assert!(root_empty.items.is_empty());
}

#[test]
fn json_caps_items_at_the_limit_and_sets_truncated() {
    let data: Vec<Value> = (0..=MAX_TORRENTS_PER_SITE_PAGE)
        .map(|index| json!({"attributes": {"name": format!("Item {index}"), "size": 1024}}))
        .collect();
    let value = json!({"data": data});
    let page = parse_json_torrents(&value, &base("https://tracker.test/"), None)
        .expect("large unit3d json parses");
    assert_eq!(page.items.len(), MAX_TORRENTS_PER_SITE_PAGE);
    assert!(page.truncated);
    assert!(page.can_continue);
    assert_eq!(page.items[0].title, "Item 0");
}

// ---------------------------------------------------------------------------
// SiteIndexer 端到端（本地 mock HTTP + 临时 SQLite）
// ---------------------------------------------------------------------------

const SEARCH_HTML: &str = r#"<html><body><table class="torrents"><tbody>
<tr><td><a href="details.php?id=1">Indexer Movie</a></td><td><a href="download.php?id=1">DL</a></td><td>1 GB</td><td>5</td><td>2</td><td>9</td></tr>
</tbody></table></body></html>"#;

const SEARCH_RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
<item><title>Indexer RSS Item</title><link>details.php?id=9</link>
<enclosure url="download.php?id=9" length="2048"/>
<torznab:attr name="seeders" value="3"/></item>
</channel></rss>"#;

fn indexer_json_body() -> Value {
    json!({
        "data": [{
            "attributes": {
                "name": "Indexer JSON Item",
                "description": "Indexer JSON description",
                "size": 4096,
                "seeders": 4,
                "leechers": 1,
                "completed": 2,
                "download_link": "/download.php?id=10",
                "details_link": "/details.php?id=10"
            }
        }]
    })
}

fn site(base_url: &str) -> SiteRecord {
    SiteRecord {
        id: 1,
        name: "Mock Site".to_owned(),
        domain: "127.0.0.1".to_owned(),
        url: base_url.to_owned(),
        priority: 1,
        rss: None,
        cookie: None,
        ua: None,
        apikey: None,
        token: None,
        filter: None,
        note: None,
        limit_interval: None,
        limit_count: None,
        limit_seconds: None,
        timeout: 10,
        is_active: true,
        updated_at: 0,
    }
}

async fn stats_repo(label: &str) -> (SiteStatisticRepo, TempDir) {
    let dir = TempDir::new(label);
    let db_path = dir.path().join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("test database initializes");
    let pool = database.pool().clone();
    // site_statistics.domain 有外键约束：统计域名必须对应现存站点。
    let sites = SiteRepo::new(
        pool.clone(),
        CredentialVault::generate().expect("test vault"),
    );
    sites
        .create(&NewSite {
            name: "Stats Site".to_owned(),
            domain: "127.0.0.1".to_owned(),
            url: "http://127.0.0.1".to_owned(),
            priority: 1,
            rss: None,
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note: None,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 15,
            is_active: true,
        })
        .await
        .expect("stats site is created");
    let stats = SiteStatisticRepo::new(pool);
    (stats, dir)
}

async fn counts(stats: &SiteStatisticRepo) -> (i64, i64) {
    match stats
        .get_by_domain("127.0.0.1")
        .await
        .expect("stat lookup succeeds")
    {
        Some(record) => (record.success, record.fail),
        None => (0, 0),
    }
}

#[tokio::test]
async fn indexer_fetch_search_routes_html_rss_and_json_and_records_stats() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/torrents.php" => {
            MockResponse::text(200, SEARCH_HTML).header("Content-Type", "text/html; charset=utf-8")
        }
        "/api/torrents" => MockResponse::json(200, indexer_json_body()),
        "/rss" => MockResponse::text(200, SEARCH_RSS)
            .header("Content-Type", "application/rss+xml; charset=utf-8"),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let (stats, _dir) = stats_repo("indexer-routes").await;
    let http = HttpClient::new(4, 2).expect("http client builds");
    let indexer = SiteIndexer::new(http.clone(), stats.clone());
    assert!(Arc::ptr_eq(&indexer.http().controls(), &http.controls()));

    let mut html_site = site(&server.base_url());
    html_site.id = 1;
    html_site.cookie = Some("uid=1; pass=test-cookie".to_owned());
    html_site.ua = Some("OmniPilotTest/1.0".to_owned());
    html_site.apikey = Some("test-api-key".to_owned());
    html_site.token = Some("test-token".to_owned());
    html_site.note = Some(json!({"schema": "nexusphp"}));
    let page = indexer
        .fetch_search(&html_site, "big movie", Some("movie"), 0)
        .await
        .expect("html search succeeds");
    assert_eq!(page.page, 0);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].title, "Indexer Movie");
    assert_eq!(page.items[0].seeders, 5);
    let request = server.requests().pop().expect("html request recorded");
    assert_eq!(request.path, "/torrents.php");
    assert_eq!(request.query_param("search").as_deref(), Some("big movie"));
    assert_eq!(request.query_param("page").as_deref(), Some("1"));
    assert_eq!(
        request.headers.get("cookie").map(String::as_str),
        Some("uid=1; pass=test-cookie")
    );
    assert_eq!(
        request.headers.get("user-agent").map(String::as_str),
        Some("OmniPilotTest/1.0")
    );
    assert_eq!(
        request.headers.get("x-api-key").map(String::as_str),
        Some("test-api-key")
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer test-token")
    );
    assert_eq!(counts(&stats).await, (1, 0));

    let mut json_site = site(&server.base_url());
    json_site.id = 2;
    json_site.note = Some(json!({"schema": "unit3d"}));
    let page = indexer
        .fetch_search(&json_site, "big movie", None, 0)
        .await
        .expect("json search succeeds");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].title, "Indexer JSON Item");
    assert_eq!(
        page.items[0].enclosure.as_deref(),
        Some(format!("{}/download.php?id=10", server.base_url()).as_str())
    );
    let request = server.requests().pop().expect("json request recorded");
    assert_eq!(request.path, "/api/torrents");
    assert_eq!(request.query_param("search").as_deref(), Some("big movie"));
    assert_eq!(request.query_param("page").as_deref(), Some("1"));
    assert_eq!(request.query_param("perPage").as_deref(), Some("100"));
    assert_eq!(counts(&stats).await, (2, 0));

    let mut rss_site = site(&server.base_url());
    rss_site.id = 3;
    rss_site.rss = Some(format!("{}/rss?passkey=test-rss-secret", server.base_url()));
    rss_site.note = Some(json!({"schema": "torznab"}));
    let page = indexer
        .fetch_search(&rss_site, "big movie", None, 0)
        .await
        .expect("rss search succeeds");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].title, "Indexer RSS Item");
    assert_eq!(page.items[0].seeders, 3);
    assert_eq!(page.items[0].size, 2048);
    assert_eq!(
        page.items[0].page_url.as_deref(),
        Some(format!("{}/details.php?id=9", server.base_url()).as_str())
    );
    let request = server.requests().pop().expect("rss request recorded");
    assert_eq!(request.path, "/rss");
    assert_eq!(request.query_param("t").as_deref(), Some("search"));
    assert_eq!(request.query_param("q").as_deref(), Some("big movie"));
    assert_eq!(
        request.query_param("passkey").as_deref(),
        Some("test-rss-secret")
    );
    assert_eq!(counts(&stats).await, (3, 0));
}

#[tokio::test]
async fn indexer_sniffs_response_kind_when_schema_is_missing() {
    let json_text = indexer_json_body().to_string();
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/torrents.php" => MockResponse::json(200, indexer_json_body()),
        "/feed" => MockResponse::text(200, SEARCH_RSS)
            .header("Content-Type", "application/rss+xml; charset=utf-8"),
        "/sniff-json" => {
            MockResponse::text(200, &json_text).header("Content-Type", "text/html; charset=utf-8")
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let (stats, _dir) = stats_repo("indexer-sniff").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );

    let mut json_site = site(&server.base_url());
    json_site.id = 1;
    let page = indexer
        .fetch_search(&json_site, "sniff", None, 0)
        .await
        .expect("json content type routes to json parser");
    assert_eq!(page.items[0].title, "Indexer JSON Item");

    let mut feed_site = site(&server.base_url());
    feed_site.id = 2;
    feed_site.note = Some(json!({"search_path": "/feed"}));
    let page = indexer
        .fetch_search(&feed_site, "sniff", None, 0)
        .await
        .expect("xml content type routes to feed parser");
    assert_eq!(page.items[0].title, "Indexer RSS Item");
    let request = server.requests().pop().expect("feed request recorded");
    assert_eq!(request.path, "/feed");
    assert_eq!(request.query_param("page").as_deref(), Some("1"));

    let mut sniff_site = site(&server.base_url());
    sniff_site.id = 3;
    sniff_site.note = Some(json!({"search_path": "/sniff-json"}));
    let page = indexer
        .fetch_search(&sniff_site, "sniff", None, 0)
        .await
        .expect("json body with html content type still routes to json");
    assert_eq!(page.items[0].title, "Indexer JSON Item");
    assert_eq!(counts(&stats).await, (3, 0));
}

#[tokio::test]
async fn indexer_browse_expands_url_templates_and_encodes_keywords() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/torrents.php" => {
            MockResponse::text(200, SEARCH_HTML).header("Content-Type", "text/html; charset=utf-8")
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let (stats, _dir) = stats_repo("indexer-template").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );
    let mut browse_site = site(&server.base_url());
    browse_site.note = Some(json!({
        "schema": "nexusphp",
        "search_path": "/torrents.php?search={keyword}&page={page}&cat={cat}&mtype={mtype}"
    }));
    let page = indexer
        .fetch_browse(&browse_site, Some("a&b c/d"), Some("movie"), Some("401"), 2)
        .await
        .expect("browse succeeds");
    assert_eq!(page.page, 2);
    assert_eq!(page.items.len(), 1);
    let request = server.requests().pop().expect("browse request recorded");
    assert_eq!(request.path, "/torrents.php");
    assert_eq!(request.query_param("search").as_deref(), Some("a&b c/d"));
    assert_eq!(request.query_param("page").as_deref(), Some("3"));
    assert_eq!(request.query_param("cat").as_deref(), Some("401"));
    assert_eq!(request.query_param("mtype").as_deref(), Some("movie"));

    let page = indexer
        .fetch_browse(&browse_site, None, None, None, 0)
        .await
        .expect("browse without keyword succeeds");
    assert_eq!(page.items.len(), 1);
    let request = server.requests().pop().expect("browse request recorded");
    assert_eq!(request.query_param("search").as_deref(), Some(""));
    assert_eq!(request.query_param("page").as_deref(), Some("1"));
    assert_eq!(counts(&stats).await, (2, 0));
}

#[tokio::test]
async fn indexer_records_failures_for_status_parse_and_config_errors() {
    let server =
        MockServer::start(|request| match request.path.as_str() {
            "/torrents.php" => MockResponse::text(500, "server exploded"),
            "/ok" => MockResponse::text(200, SEARCH_HTML)
                .header("Content-Type", "text/html; charset=utf-8"),
            "/badjson" => MockResponse::text(200, "{not valid json")
                .header("Content-Type", "application/json"),
            _ => MockResponse::text(404, "not found"),
        })
        .await;
    let (stats, _dir) = stats_repo("indexer-errors").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );

    let mut failing_site = site(&server.base_url());
    failing_site.id = 1;
    failing_site.note = Some(json!({"schema": "nexusphp"}));
    let error = indexer
        .fetch_search(&failing_site, "x", None, 0)
        .await
        .expect_err("500 must be an error");
    assert!(
        matches!(error, ClientError::Status { status: 500, .. }),
        "unexpected error: {error:?}"
    );
    assert_eq!(counts(&stats).await, (0, 1));

    let mut ok_site = site(&server.base_url());
    ok_site.id = 2;
    ok_site.note = Some(json!({"schema": "nexusphp", "search_path": "/ok"}));
    indexer
        .fetch_search(&ok_site, "x", None, 0)
        .await
        .expect("ok page succeeds");
    assert_eq!(counts(&stats).await, (1, 1));

    let mut bad_json_site = site(&server.base_url());
    bad_json_site.id = 3;
    bad_json_site.note = Some(json!({"schema": "unit3d", "search_path": "/badjson"}));
    let error = indexer
        .fetch_search(&bad_json_site, "x", None, 0)
        .await
        .expect_err("invalid json must be an error");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
    assert_eq!(counts(&stats).await, (1, 2));

    let mut missing_rss_site = site(&server.base_url());
    missing_rss_site.id = 4;
    missing_rss_site.note = Some(json!({"schema": "rss"}));
    let error = indexer
        .fetch_search(&missing_rss_site, "x", None, 0)
        .await
        .expect_err("missing rss config must be an error");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(counts(&stats).await, (1, 3));
}

fn ok_result(result: &SiteTestResult) {
    assert!(result.ok, "expected ok, got: {result:?}");
}

#[tokio::test]
async fn indexer_test_site_detects_login_redirects_and_login_pages() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/" => MockResponse::text(200, "<html><body>Welcome to the tracker</body></html>")
            .header("Content-Type", "text/html; charset=utf-8"),
        "/not-logged" => MockResponse::text(200, "You are not logged in. Please sign in.")
            .header("Content-Type", "text/html; charset=utf-8"),
        "/auth-form" => MockResponse::text(
            200,
            "<html><body><form action=\"login.php\" method=\"post\"><input type=\"password\" name=\"password\"/></form></body></html>",
        )
        .header("Content-Type", "text/html; charset=utf-8"),
        "/redirect" => MockResponse::new(302)
            .header("Location", "/login.php")
            .body(Vec::new()),
        "/login.php" => MockResponse::text(
            200,
            "<html><body><form action=\"login.php\" method=\"post\"><input type=\"password\" name=\"password\"/></form></body></html>",
        )
        .header("Content-Type", "text/html; charset=utf-8"),
        "/error" => MockResponse::text(500, "server exploded"),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let (stats, _dir) = stats_repo("indexer-test-site").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );

    let mut probe = site(&server.base_url());
    let result = indexer.test_site(&probe).await;
    ok_result(&result);
    assert_eq!(result.status, Some(200));
    assert!(result.message.contains("reachable"));
    assert_eq!(counts(&stats).await, (1, 0));

    probe.url = format!("{}/not-logged", server.base_url());
    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "login marker must fail: {result:?}");
    assert_eq!(result.status, Some(200));
    assert!(result.message.contains("login"));
    assert_eq!(counts(&stats).await, (1, 1));

    probe.url = format!("{}/auth-form", server.base_url());
    probe.cookie = Some("uid=1; pass=test-cookie".to_owned());
    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "login form with cookie must fail: {result:?}");
    assert!(result.message.contains("login"));
    assert_eq!(counts(&stats).await, (1, 2));

    probe.cookie = None;
    let result = indexer.test_site(&probe).await;
    ok_result(&result);
    assert_eq!(counts(&stats).await, (2, 2));

    probe.url = format!("{}/redirect", server.base_url());
    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "login redirect must fail: {result:?}");
    assert_eq!(result.status, Some(200));
    assert_eq!(result.message, "站点重定向至登录页，请检查 Cookie");
    assert!(!result.message.contains("/login.php"));
    assert_eq!(counts(&stats).await, (2, 3));

    probe.url = format!("{}/error", server.base_url());
    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "500 must fail: {result:?}");
    assert_eq!(result.status, Some(500));
    assert!(result.message.contains("500"));
    assert_eq!(counts(&stats).await, (2, 4));

    probe.url = "not a valid site url".to_owned();
    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "invalid url must fail: {result:?}");
    assert_eq!(result.status, None);
    assert!(result.message.contains("invalid site url"));
    assert_eq!(counts(&stats).await, (2, 5));
}

#[tokio::test]
async fn indexer_records_timeouts_as_failures() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/slow" => MockResponse::text(200, SEARCH_HTML)
            .header("Content-Type", "text/html; charset=utf-8")
            .delay(Duration::from_secs(5)),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let (stats, _dir) = stats_repo("indexer-timeout").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );
    let mut slow_site = site(&server.base_url());
    slow_site.timeout = 1;
    slow_site.note = Some(json!({"schema": "nexusphp", "search_path": "/slow"}));
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(9),
        indexer.fetch_search(&slow_site, "slow", None, 0),
    )
    .await
    .expect("fetch finishes within the test timeout");
    let elapsed = started.elapsed();
    let error = result.expect_err("slow response must time out");
    assert!(
        matches!(error, ClientError::Timeout(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(2500),
        "timeout should be clamped to at least 3s, was {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(9));
    assert_eq!(counts(&stats).await, (0, 1));
}

// ---------------------------------------------------------------------------
// 红队加固：HTML / feed / JSON 资源上限与凭据脱敏
// ---------------------------------------------------------------------------

#[test]
fn nexusphp_deep_html_is_accepted_at_moderate_depth_and_rejected_beyond_the_limit() {
    let nested = format!("{}{}", "<div>".repeat(2000), NEXUSPHP_HTML);
    let started = Instant::now();
    let page = parse_nexusphp_html(&nested, &base("https://tracker.test/"), None)
        .expect("2000 nested divs still parse");
    assert_eq!(page.items.len(), 2);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "deep html parse took {:?}",
        started.elapsed()
    );

    let too_deep = format!("{}{}", "<div>".repeat(5000), NEXUSPHP_HTML);
    let error = parse_nexusphp_html(&too_deep, &base("https://tracker.test/"), None)
        .expect_err("5000 nested divs must be rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );

    let too_many_nodes = format!("{}{}", "<br>".repeat(100_001), NEXUSPHP_HTML);
    let error = parse_nexusphp_html(&too_many_nodes, &base("https://tracker.test/"), None)
        .expect_err("more than 100_000 tags must be rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
}

#[test]
fn nexusphp_prescan_rejects_self_closing_non_void_and_mismatched_closers() {
    for malicious in [
        format!("{}{}", "<div/>".repeat(5000), NEXUSPHP_HTML),
        format!("{}{}", "<div></x>".repeat(5000), NEXUSPHP_HTML),
    ] {
        let started = Instant::now();
        let error = parse_nexusphp_html(&malicious, &base("https://tracker.test/"), None)
            .expect_err("non-void self-closing / mismatched closers must count toward depth");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error: {error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "malicious prescan took {:?}",
            started.elapsed()
        );
    }
}

#[test]
fn nexusphp_prescan_rejects_comment_cdata_quote_and_scope_bypasses() {
    let tail = "<div>".repeat(5000);
    for prefix in [
        "<!--x--!>",
        "<!-->",
        "<!--->",
        "<![CDATA[>",
        "<div \">",
        "<div =\"foo>",
        "<div = \"foo>",
        "<div a/=\"x>",
        "<div a=\"x\" =\"y>",
        "<div a=b =\"y>",
        "</div =\"x>",
        "<div\" = \"foo>",
        "</div\" = \"foo>",
        "<div=\"foo>",
    ] {
        let malicious = format!("{prefix}{tail}");
        let started = Instant::now();
        let error = parse_nexusphp_html(&malicious, &base("https://tracker.test/"), None)
            .expect_err("comment/CDATA/quote bypass must not hide nested tags");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error for {prefix:?}: {error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "malicious prescan for {prefix:?} took {:?}",
            started.elapsed()
        );
    }

    // 模板内容 fragment 继承 template 深度，不能从根重新计数。
    let template_bypass = format!("{}<template>{}", "<div>".repeat(3000), "<div>".repeat(2000));
    let error = parse_nexusphp_html(&template_bypass, &base("https://tracker.test/"), None)
        .expect_err("template contents must inherit template depth");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected template error: {error:?}"
    );

    // td 是通用作用域边界：`</div>` 不能弹出外层 div，重复拼装必须触发深度上限。
    let mut scoped = String::new();
    for _ in 0..100 {
        scoped.push_str("<div><table><tr><td>");
        scoped.push_str(&"<span>".repeat(100));
        scoped.push_str("</div>");
    }
    let error = parse_nexusphp_html(&scoped, &base("https://tracker.test/"), None)
        .expect_err("scope boundary must prevent popping outer div");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );

    // 正常表格结束标签仍可在 table scope 中关闭单元格/行/表格。
    let valid = format!(
        "<div><table><tr><td><span></span></td></tr></table></div>{}",
        NEXUSPHP_HTML
    );
    let page = parse_nexusphp_html(&valid, &base("https://tracker.test/"), None)
        .expect("well-formed table closers remain valid");
    assert_eq!(page.items.len(), 2);
}

#[test]
fn nexusphp_prescan_ignores_comments_script_style_and_void_tags() {
    let noise = "<div>".repeat(5000);
    let html = format!(
        "<!-- {noise} --><script>var marker = '{noise}';</script><style>/* {noise} */</style><div>{}</div>{}",
        "<br>".repeat(5000),
        NEXUSPHP_HTML
    );
    let page = parse_nexusphp_html(&html, &base("https://tracker.test/"), None)
        .expect("raw text and void tags do not count as nesting");
    assert_eq!(page.items.len(), 2);
}

#[test]
fn nexusphp_stops_before_parsing_rows_past_the_limit() {
    let mut html = String::from("<table class=\"torrents\"><tbody>");
    for index in 0..MAX_TORRENTS_PER_SITE_PAGE {
        html.push_str(&format!(
            "<tr><td><a href=\"details.php?id={index}\">Title {index}</a></td></tr>"
        ));
    }
    let huge_promo = "x".repeat(200_000);
    let deep_promo = "<div class=\"promo\">a".repeat(2000);
    html.push_str(&format!(
        "<tr><td><a href=\"details.php?id=500\">Title 500</a><span class=\"promo\">{huge_promo}</span>{deep_promo}</td></tr>"
    ));
    html.push_str("</tbody></table>");
    let started = Instant::now();
    let page = parse_nexusphp_html(&html, &base("https://tracker.test/"), None)
        .expect("the row past the limit is never parsed");
    assert_eq!(page.items.len(), MAX_TORRENTS_PER_SITE_PAGE);
    assert!(page.truncated);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "capped html parse took {:?}",
        started.elapsed()
    );
}

#[test]
fn nexusphp_promo_reads_only_direct_text_children() {
    let html = r#"<table class="torrents"><tbody>
<tr><td><a href="details.php?id=1">Direct</a><div class="promo">Free</div></td><td>1 GB</td></tr>
<tr><td><a href="details.php?id=2">Nested</a><div class="promo"><span>Free</span></div></td><td>1 GB</td></tr>
</tbody></table>"#;
    let page =
        parse_nexusphp_html(html, &base("https://tracker.test/"), None).expect("promo page parses");
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].downloadvolumefactor, Some(0.0));
    assert_eq!(
        page.items[1].downloadvolumefactor, None,
        "nested promo text must not be read"
    );
}

#[test]
fn nexusphp_promo_text_is_capped_and_fast() {
    let huge = "Free ".repeat(100_000);
    let html = format!(
        "<table class=\"torrents\"><tbody><tr><td><a href=\"details.php?id=1\">Huge Promo</a><span class=\"promo\">{huge}</span></td><td>1 GB</td></tr></tbody></table>"
    );
    let started = Instant::now();
    let page = parse_nexusphp_html(&html, &base("https://tracker.test/"), None)
        .expect("huge promo text parses");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].downloadvolumefactor, Some(0.0));
    assert_eq!(page.items[0].volume_factor.as_deref(), Some("Free"));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "huge promo parse took {:?}",
        started.elapsed()
    );
}

#[test]
fn feed_stops_before_parsing_items_past_the_limit() {
    let mut xml = String::from("<rss version=\"2.0\"><channel>");
    for index in 0..MAX_TORRENTS_PER_SITE_PAGE {
        xml.push_str(&format!(
            "<item><title>Item {index}</title><link>details.php?id={index}</link></item>"
        ));
    }
    xml.push_str("<item><title>");
    xml.push_str(&"x".repeat(2_000_000));
    let started = Instant::now();
    let page = parse_feed_xml(xml.as_bytes(), &base("https://tracker.test/"))
        .expect("the oversized tail after the limit is never parsed");
    assert_eq!(page.items.len(), MAX_TORRENTS_PER_SITE_PAGE);
    assert!(page.truncated);
    assert!(page.can_continue);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "capped feed parse took {:?}",
        started.elapsed()
    );
}

#[test]
fn feed_rejects_excessive_nesting_and_field_counts() {
    let base = base("https://tracker.test/");
    let ok_xml = format!(
        "<rss><channel><item><title>Deep</title>{}{}</item></channel></rss>",
        "<x>".repeat(60),
        "</x>".repeat(60)
    );
    let page = parse_feed_xml(ok_xml.as_bytes(), &base).expect("depth 63 is allowed");
    assert_eq!(page.items.len(), 1);

    let deep_xml = format!(
        "<rss><channel><item><title>Deep</title>{}{}</item></channel></rss>",
        "<x>".repeat(70),
        "</x>".repeat(70)
    );
    let error = parse_feed_xml(deep_xml.as_bytes(), &base).expect_err("depth 70 is rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );

    let attrs: String = (0..65).map(|index| format!(" a{index}=\"v\"")).collect();
    let attr_xml =
        format!("<rss><channel><item><title{attrs}>Many attrs</title></item></channel></rss>");
    let error = parse_feed_xml(attr_xml.as_bytes(), &base).expect_err("65 attributes are rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );

    let categories: String = (0..70)
        .map(|index| format!("<category>c{index}</category>"))
        .collect();
    let cat_xml =
        format!("<rss><channel><item><title>Many cats</title>{categories}</item></channel></rss>");
    let error = parse_feed_xml(cat_xml.as_bytes(), &base).expect_err("70 fields are rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
}

#[test]
fn feed_capture_text_is_capped_incrementally() {
    let huge = "a".repeat(100_000);
    let xml = format!("<rss><channel><item><title>{huge}</title></item></channel></rss>");
    let started = Instant::now();
    let page =
        parse_feed_xml(xml.as_bytes(), &base("https://tracker.test/")).expect("huge title parses");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].title.chars().count(), 8192);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "huge title parse took {:?}",
        started.elapsed()
    );
}

#[test]
fn streaming_json_matches_the_value_parser() {
    let base = base("https://tracker.test/");
    for value in [unit3d_json(), gazelle_json()] {
        let bytes = serde_json::to_vec(&value).expect("fixture serializes");
        let streamed =
            parse_json_torrents_streaming(&bytes, &base, None).expect("streamed json parses");
        let parsed = parse_json_torrents(&value, &base, None).expect("value json parses");
        assert_eq!(streamed, parsed);
    }
    let (value, note) = custom_mapping_json();
    let bytes = serde_json::to_vec(&value).expect("fixture serializes");
    let streamed = parse_json_torrents_streaming(&bytes, &base, Some(&note))
        .expect("streamed custom mapping parses");
    let parsed =
        parse_json_torrents(&value, &base, Some(&note)).expect("value custom mapping parses");
    assert_eq!(streamed, parsed);
}

#[test]
fn streaming_json_tolerates_wrong_types_like_the_value_parser() {
    let weird = json!({
        "data": [
            {
                "attributes": {
                    "name": "Weird Item",
                    "description": 42,
                    "size": "not-a-size",
                    "seeders": {"x": 1},
                    "download_link": 123,
                    "details_link": {"bad": true}
                }
            },
            {"attributes": null},
            "not-an-object",
            {"attributes": {"name": "After Junk", "size": 5, "seeders": 1}}
        ]
    });
    let bytes = serde_json::to_vec(&weird).expect("fixture serializes");
    let streamed = parse_json_torrents_streaming(&bytes, &base("https://tracker.test/"), None)
        .expect("streamed weird json parses");
    let parsed = parse_json_torrents(&weird, &base("https://tracker.test/"), None)
        .expect("value weird json parses");
    assert_eq!(streamed, parsed);
    assert_eq!(streamed.items.len(), 2);
}

#[test]
fn streaming_json_caps_oversized_arrays_without_building_the_whole_tree() {
    let description = "d".repeat(8000);
    let items: Vec<Value> = (0..600)
        .map(|index| {
            json!({
                "attributes": {
                    "name": format!("Huge Item {index}"),
                    "description": description,
                    "size": 4096,
                    "seeders": 1,
                    "leechers": 2,
                    "completed": 3,
                    "download_link": format!("/download.php?id={index}"),
                    "details_link": format!("/details.php?id={index}")
                }
            })
        })
        .collect();
    let value = json!({"data": items});
    let bytes = serde_json::to_vec(&value).expect("huge fixture serializes");
    assert!(
        bytes.len() > 4 * 1024 * 1024,
        "fixture should exceed 4 MiB, got {}",
        bytes.len()
    );
    let started = Instant::now();
    let page = parse_json_torrents_streaming(&bytes, &base("https://tracker.test/"), None)
        .expect("huge json streams");
    assert_eq!(page.items.len(), MAX_TORRENTS_PER_SITE_PAGE);
    assert!(page.truncated);
    assert!(page.can_continue);
    assert_eq!(page.items[0].title, "Huge Item 0");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "streaming took {:?}",
        started.elapsed()
    );
}

#[test]
fn streaming_json_rejects_excessive_depth_and_object_keys() {
    let base = base("https://tracker.test/");
    let mut nested = json!({"data": []});
    for _ in 0..70 {
        nested = json!([nested]);
    }
    let bytes = serde_json::to_vec(&nested).expect("nested fixture serializes");
    let error =
        parse_json_torrents_streaming(&bytes, &base, None).expect_err("depth 70 must be rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("nesting is too deep"),
        "unexpected error: {error}"
    );

    let mut object = serde_json::Map::new();
    for index in 0..600 {
        object.insert(format!("key{index}"), json!(index));
    }
    let bytes = serde_json::to_vec(&Value::Object(object)).expect("wide object serializes");
    let error =
        parse_json_torrents_streaming(&bytes, &base, None).expect_err("600 keys must be rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("too many keys"),
        "unexpected error: {error}"
    );

    // 超过 500 个元素后的尾部元素也不能绕过深度上限（skip visitor 不构造 Value）。
    let mut deep_tail = json!({"leaf": true});
    for _ in 0..70 {
        deep_tail = json!([deep_tail]);
    }
    let mut items: Vec<Value> = (0..500).map(|index| json!(index)).collect();
    items.push(deep_tail);
    let bytes = serde_json::to_vec(&json!({"data": items})).expect("deep tail serializes");
    let error = parse_json_torrents_streaming(&bytes, &base, None)
        .expect_err("deep tail beyond 500 elements must be rejected");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("nesting is too deep"),
        "unexpected error: {error}"
    );
}

#[test]
fn streaming_json_reports_invalid_and_trailing_input_as_invalid_response() {
    let base = base("https://tracker.test/");
    for raw in [&b"{not json"[..], &b"{\"data\": []} trailing"[..], &b""[..]] {
        let error = parse_json_torrents_streaming(raw, &base, None)
            .expect_err("invalid json must be rejected");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error for {raw:?}: {error:?}"
        );
    }
}

#[tokio::test]
async fn indexer_redacts_site_secrets_from_error_messages() {
    let server =
        MockServer::start(|request| MockResponse::text(403, &format!("denied {}", request.target)))
            .await;
    let (stats, _dir) = stats_repo("indexer-redaction").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );

    let mut html_site = site(&server.base_url());
    html_site.id = 101;
    html_site.note = Some(json!({
        "schema": "nexusphp",
        "search_path": "/api/PATHSEGMENT42?search={keyword}"
    }));
    let error = indexer
        .fetch_search(&html_site, "KEYWORDSECRET42", None, 0)
        .await
        .expect_err("403 must be an error");
    let text = error.to_string();
    assert!(
        text.contains("denied"),
        "the error must carry the response body snippet: {text}"
    );
    assert!(
        !text.contains("PATHSEGMENT42"),
        "path secret leaked: {text}"
    );
    assert!(
        text.contains("KEYWORDSECRET42"),
        "non-credential search keyword must not be registered as exact secret: {text}"
    );

    let mut feed_site = site(&server.base_url());
    feed_site.id = 102;
    feed_site.note = Some(json!({"schema": "rss"}));
    feed_site.rss = Some(format!("{}/rss?passkey=QUERYSECRET42", server.base_url()));
    let error = indexer
        .fetch_search(&feed_site, "keyword", None, 0)
        .await
        .expect_err("403 must be an error");
    let text = error.to_string();
    assert!(
        text.contains("denied"),
        "the error must carry the response body snippet: {text}"
    );
    assert!(
        !text.contains("QUERYSECRET42"),
        "rss passkey leaked: {text}"
    );

    let mut probe = site(&server.base_url());
    probe.id = 103;
    probe.url = format!("{}/SITEURLSECRET42", server.base_url());
    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "403 must fail the site probe: {result:?}");
    assert!(
        result.message.contains("denied"),
        "the probe message must carry the response body snippet: {}",
        result.message
    );
    assert!(
        !result.message.contains("SITEURLSECRET42"),
        "site url secret leaked: {}",
        result.message
    );
}

#[tokio::test]
async fn indexer_rejects_cross_origin_search_paths_without_network() {
    let server = MockServer::start(|_| MockResponse::text(200, SEARCH_HTML)).await;
    let (stats, _dir) = stats_repo("indexer-origin").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );

    let mut cross_port = site(&server.base_url());
    cross_port.id = 201;
    cross_port.note = Some(json!({
        "schema": "nexusphp",
        "search_path": "http://127.0.0.1:1/torrents.php?search={keyword}"
    }));
    let error = indexer
        .fetch_search(&cross_port, "x", None, 0)
        .await
        .expect_err("a different port must be rejected");
    assert!(
        matches!(error, ClientError::Config(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(counts(&stats).await, (0, 1));

    let mut other_host = site(&server.base_url());
    other_host.id = 202;
    other_host.note = Some(json!({
        "schema": "nexusphp",
        "search_path": "http://localhost:1/torrents.php?search={keyword}"
    }));
    let error = indexer
        .fetch_search(&other_host, "x", None, 0)
        .await
        .expect_err("a different host must be rejected");
    assert!(
        matches!(error, ClientError::Config(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(counts(&stats).await, (0, 2));

    let mut nonstandard_https = site(&server.base_url());
    nonstandard_https.id = 203;
    nonstandard_https.note = Some(json!({
        "schema": "nexusphp",
        "search_path": "https://127.0.0.1/torrents.php?search={keyword}"
    }));
    let error = indexer
        .fetch_search(&nonstandard_https, "x", None, 0)
        .await
        .expect_err("a nonstandard https port must be rejected");
    assert!(
        matches!(error, ClientError::Config(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(counts(&stats).await, (0, 3));
    assert!(
        server.requests().is_empty(),
        "rejected origins must never reach the network"
    );
}

#[tokio::test]
async fn indexer_without_stats_variants_do_not_record_outcomes() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/torrents.php" => {
            MockResponse::text(200, SEARCH_HTML).header("Content-Type", "text/html; charset=utf-8")
        }
        _ => MockResponse::text(500, "boom"),
    })
    .await;
    let (stats, _dir) = stats_repo("indexer-without-stats").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );

    let mut ok_site = site(&server.base_url());
    ok_site.id = 301;
    ok_site.note = Some(json!({"schema": "nexusphp"}));
    indexer
        .fetch_search_without_stats(&ok_site, "x", None, 0)
        .await
        .expect("search without stats succeeds");
    indexer
        .fetch_browse_without_stats(&ok_site, None, None, None, 0)
        .await
        .expect("browse without stats succeeds");
    assert_eq!(counts(&stats).await, (0, 0));

    let mut failing_site = site(&server.base_url());
    failing_site.id = 302;
    failing_site.note = Some(json!({"schema": "nexusphp", "search_path": "/fail"}));
    let error = indexer
        .fetch_search_without_stats(&failing_site, "x", None, 0)
        .await
        .expect_err("500 must be an error");
    assert!(matches!(error, ClientError::Status { status: 500, .. }));
    let error = indexer
        .fetch_browse_without_stats(&failing_site, None, None, None, 0)
        .await
        .expect_err("500 must be an error");
    assert!(matches!(error, ClientError::Status { status: 500, .. }));
    assert_eq!(counts(&stats).await, (0, 0));

    indexer
        .fetch_search(&ok_site, "x", None, 0)
        .await
        .expect("normal search succeeds");
    assert_eq!(counts(&stats).await, (1, 0));
    let _ = indexer
        .fetch_browse(&failing_site, None, None, None, 0)
        .await;
    assert_eq!(counts(&stats).await, (1, 1));
}

#[tokio::test]
async fn indexer_test_site_does_not_record_circuit_open_as_failure() {
    let server = MockServer::start(|_| MockResponse::text(500, "boom")).await;
    let (stats, _dir) = stats_repo("indexer-circuit").await;
    let indexer = SiteIndexer::new(
        HttpClient::new(4, 2).expect("http client builds"),
        stats.clone(),
    );
    let mut probe = site(&server.base_url());
    probe.id = 401;
    probe.note = Some(json!({"schema": "nexusphp"}));

    for attempt in 0..5 {
        let error = indexer
            .fetch_search(&probe, "x", None, 0)
            .await
            .expect_err("500 must be an error");
        assert!(
            matches!(error, ClientError::Status { status: 500, .. }),
            "attempt {attempt}: {error:?}"
        );
    }
    assert_eq!(counts(&stats).await, (0, 5));

    let result = indexer.test_site(&probe).await;
    assert!(!result.ok, "open breaker must fail the probe: {result:?}");
    assert!(
        result.message.contains("circuit breaker is open"),
        "unexpected message: {}",
        result.message
    );
    assert_eq!(
        counts(&stats).await,
        (0, 5),
        "circuit open must not be recorded as a new failure"
    );
    assert_eq!(server.request_count(), 5);
}
