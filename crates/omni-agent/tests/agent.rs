#![allow(missing_docs)]

use std::collections::HashSet;
use std::str::FromStr;

use omni_agent::{
    McpScope, TOOL_SPECS, find_tool, generate_api_key, hash_api_key, sanitize_tool_output,
    tool_input_schema, verify_key_hash,
};
use serde_json::json;

#[test]
fn api_key_generation_is_prefixed_unique_and_verifiable() {
    let first = generate_api_key().expect("first key");
    let second = generate_api_key().expect("second key");
    assert!(first.raw_key.starts_with("omcp_"));
    assert!(first.raw_key.len() > 32);
    assert_ne!(first.raw_key, second.raw_key);
    assert_eq!(first.key_hash, hash_api_key(&first.raw_key));
    assert_eq!(first.key_hash.len(), 64);
    assert!(first.key_prefix.len() <= 12);
    assert!(first.raw_key.starts_with(&first.key_prefix));
    assert!(verify_key_hash(&first.key_hash, &first.raw_key));
    assert!(!verify_key_hash(&first.key_hash, &second.raw_key));
    assert!(!verify_key_hash("short", &first.raw_key));
    assert!(!verify_key_hash(&"0".repeat(64), &first.raw_key));
    assert!(!first.key_hash.contains(&first.raw_key));
}

#[test]
fn scopes_parse_render_and_tool_specs_are_complete() {
    let mut names = HashSet::new();
    for scope in McpScope::ALL {
        let text = scope.as_str();
        assert_eq!(McpScope::from_str(text).expect("scope parses"), scope);
        assert_eq!(scope.to_string(), text);
        assert!(names.insert(text));
    }
    assert_eq!(McpScope::ALL.len(), 12);
    assert_eq!(McpScope::DEFAULT_READ_ONLY.len(), 6);
    assert!(McpScope::from_str("root:all").is_err());

    assert_eq!(TOOL_SPECS.len(), 15);
    let mut tool_names = HashSet::new();
    for spec in TOOL_SPECS {
        assert!(tool_names.insert(spec.name));
        assert!(find_tool(spec.name).is_some());
        let schema = tool_input_schema(spec.name);
        assert_eq!(schema["type"], "object");
    }
    assert!(find_tool("no_such_tool").is_none());
    assert!(
        find_tool("list_transfers")
            .expect("list_transfers")
            .superuser_only
    );
    assert!(
        !find_tool("list_downloads")
            .expect("list_downloads")
            .superuser_only
    );
    for name in [
        "delete_library_item",
        "inspect_library_orphans",
        "clean_library_orphans",
    ] {
        let spec = find_tool(name).expect("library safety tool");
        assert!(spec.superuser_only, "{name} must be superuser only");
        assert!(matches!(
            spec.scope,
            McpScope::LibraryWrite | McpScope::LibraryRead
        ));
    }
    assert_eq!(
        find_tool("inspect_library_orphans").expect("inspect").scope,
        McpScope::LibraryRead
    );
    assert_eq!(
        find_tool("delete_library_item").expect("delete").scope,
        McpScope::LibraryWrite
    );
    assert_eq!(
        find_tool("clean_library_orphans").expect("clean").scope,
        McpScope::LibraryWrite
    );

    let transfers = tool_input_schema("list_transfers");
    let statuses: Vec<&str> = transfers["properties"]["status"]["enum"]
        .as_array()
        .expect("status enum")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(statuses.contains(&"pending"));
    assert!(statuses.contains(&"completed"));
    assert!(statuses.contains(&"skipped"));
    assert!(statuses.contains(&"failed"));
    assert!(statuses.contains(&"rolled_back"));
    assert!(!statuses.contains(&"running"));
    assert_eq!(
        tool_input_schema("search_music")["required"],
        json!(["query"])
    );
    assert_eq!(
        tool_input_schema("create_subscription")["required"],
        json!(["title", "media_type", "media_source", "media_id"])
    );
    let create_schema = tool_input_schema("create_subscription");
    let total_episodes_limits = &create_schema["properties"]["total_episodes"];
    assert_eq!(total_episodes_limits["minimum"], 1);
    assert_eq!(total_episodes_limits["maximum"], json!(10_000));
    let season_limits = &create_schema["properties"]["season"];
    assert_eq!(season_limits["minimum"], 0);
    assert_eq!(season_limits["maximum"], json!(10_000));
    assert_eq!(
        create_schema["properties"]["episode_offset"],
        json!({
            "type": "integer",
            "minimum": -2000,
            "maximum": 2000,
            "default": 0,
            "description": "换算后的集号 = 标题里的集号 + 偏移"
        })
    );
}

#[test]
fn tool_output_sanitizer_redacts_credentials_paths_and_url_queries() {
    let input = json!({
        "token": "raw-token",
        "nested": {
            "api_key": "raw-api-key",
            "password": "raw-password",
            "cookie": "raw-cookie",
            "authorization": "Bearer raw",
            "private_key": "raw-private",
            "path": "/home/alice/private",
            "host": "nas.internal",
            "safe": "visible",
            "url": "https://example.com/file?token=url-secret&name=test"
        },
        "items": [
            {"target_dir": "/data/media", "cookie": "item-cookie", "ok": 1},
            {"source_path": "C:\\Users\\alice", "title": "movie"}
        ],
        "magnet": "magnet:?xt=urn:btih:abcdef&dn=release&tr=https://tracker.example/announce",
        "headers": {"X-Custom": "header-secret"},
        "body": "body-secret",
        "target_path": "Show/Season 01/Episode.mkv",
        "null_secret": null,
        "safe_number": 42,
        "safe_bool": false
    });
    let output = sanitize_tool_output(input);
    assert_eq!(output["token"], "[REDACTED]");
    assert_eq!(output["nested"]["api_key"], "[REDACTED]");
    assert_eq!(output["nested"]["password"], "[REDACTED]");
    assert_eq!(output["nested"]["cookie"], "[REDACTED]");
    assert_eq!(output["nested"]["authorization"], "[REDACTED]");
    assert_eq!(output["nested"]["private_key"], "[REDACTED]");
    assert_eq!(output["nested"]["path"], "[REDACTED]");
    assert_eq!(output["nested"]["host"], "[REDACTED]");
    assert_eq!(output["nested"]["safe"], "visible");
    let redacted_url = output["nested"]["url"].as_str().expect("url");
    assert!(redacted_url.starts_with("https://example.com/file?"));
    assert!(redacted_url.contains("token="));
    assert!(redacted_url.contains("name="));
    assert!(!redacted_url.contains("url-secret"));
    assert!(!redacted_url.contains("name=test"));
    assert_eq!(output["items"][0]["target_dir"], "[REDACTED]");
    assert_eq!(output["items"][0]["cookie"], "[REDACTED]");
    assert_eq!(output["items"][0]["ok"], 1);
    assert_eq!(output["items"][1]["source_path"], "[REDACTED]");
    assert_eq!(output["items"][1]["title"], "movie");
    let magnet = output["magnet"].as_str().expect("magnet");
    assert!(magnet.starts_with("magnet:"));
    assert!(magnet.contains("xt="));
    assert!(magnet.contains("dn=release"));
    assert!(!magnet.contains("tracker.example"));
    assert_eq!(output["headers"], "[REDACTED]");
    assert_eq!(output["body"], "[REDACTED]");
    assert_eq!(output["target_path"], "[REDACTED]");
    assert!(output["null_secret"].is_null());
    assert_eq!(output["safe_number"], 42);
    assert_eq!(output["safe_bool"], false);
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "raw-token",
        "raw-api-key",
        "raw-password",
        "raw-cookie",
        "raw-private",
        "/home/alice/private",
        "nas.internal",
        "url-secret",
        "item-cookie",
        "tracker.example",
        "header-secret",
        "body-secret",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret}");
    }
}

#[test]
fn tool_output_sanitizer_redacts_bracketed_query_secret_and_following_parameters() {
    let output = sanitize_tool_output(json!({
        "message": "https://x/?api_key=[secret]&foo=SECRET"
    }));
    let text = output["message"].as_str().expect("sanitized message");
    assert!(!text.contains("secret"), "bracketed secret leaked: {text}");
    assert!(
        !text.contains("SECRET"),
        "following query parameter leaked: {text}"
    );
    assert!(
        !text.contains("foo=SECRET"),
        "following parameter leaked: {text}"
    );
    assert!(
        text.contains("api_key="),
        "api_key parameter missing: {text}"
    );
    assert!(text.contains("foo="), "following parameter missing: {text}");
}

#[test]
fn tool_output_sanitizer_redacts_nested_bracket_and_ipv6_urls() {
    let nested = format!("https://x/?p=[{}]&session=TOPSECRET", omni_core::REDACTED);
    let ipv6 = "https://[2001:4860:4860::8888]?foo=BAR".to_owned();
    let ipv6_port = "https://[2001:4860:4860::8888]:443/path?session=SECRET".to_owned();
    let unclosed = format!("https://x/?api_key={}&foo=SECRET", omni_core::REDACTED);
    let extra = format!("https://x/?a={}]&session=TOPSECRET", omni_core::REDACTED);
    let outer_marker = "[https://x/?api_key=[secret]] trailing";
    let output = sanitize_tool_output(json!({
        "nested": nested,
        "ipv6": ipv6,
        "ipv6_port": ipv6_port,
        "unclosed": unclosed,
        "extra": extra,
        "outer_marker": outer_marker,
        "outer": "[https://x/?a=1] trailing",
        "closed": "https://x/?api_key=[secret]&foo=SECRET",
    }));
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in ["TOPSECRET", "BAR", "SECRET", "secret"] {
        assert!(!text.contains(secret), "secret leaked: {secret} in {text}");
    }
    let nested_text = output["nested"].as_str().expect("nested");
    assert!(nested_text.starts_with("https://x/"), "{nested_text}");
    assert!(nested_text.contains("session="), "{nested_text}");
    let ipv6_text = output["ipv6"].as_str().expect("ipv6");
    assert!(ipv6_text.contains("[2001:4860:4860::8888]"), "{ipv6_text}");
    assert!(ipv6_text.contains("foo="), "{ipv6_text}");
    let ipv6_port_text = output["ipv6_port"].as_str().expect("ipv6_port");
    assert!(
        ipv6_port_text.contains("[2001:4860:4860::8888]"),
        "{ipv6_port_text}"
    );
    assert!(ipv6_port_text.contains("session="), "{ipv6_port_text}");
    let outer = output["outer"].as_str().expect("outer");
    assert!(outer.ends_with("] trailing"), "{outer}");
    let extra_text = output["extra"].as_str().expect("extra");
    assert!(extra_text.contains("session="), "{extra_text}");
    let outer_marker_text = output["outer_marker"].as_str().expect("outer_marker");
    assert!(
        outer_marker_text.ends_with("] trailing"),
        "{outer_marker_text}"
    );
    let unclosed_text = output["unclosed"].as_str().expect("unclosed");
    assert!(unclosed_text.contains("foo="), "{unclosed_text}");
}

#[test]
fn tool_output_sanitizer_redacts_camel_case_sensitive_keys() {
    let output = sanitize_tool_output(json!({
        "accessToken": "camel-access-secret",
        "refreshToken": "camel-refresh-secret",
        "privateKey": "camel-private-secret",
        "xApiKey": "camel-x-api-secret",
        "APIKey": "camel-api-secret",
        "clientSecret": "camel-client-secret",
        "tokenCount": 7,
        "secretCount": 3,
        "displayName": "visible",
        "safeKeyName": "visible-key-name",
    }));
    for key in [
        "accessToken",
        "refreshToken",
        "privateKey",
        "xApiKey",
        "APIKey",
        "clientSecret",
        "safeKeyName",
    ] {
        assert_eq!(output[key], omni_core::REDACTED, "{key} must stay redacted");
    }
    assert_eq!(output["tokenCount"], 7);
    assert_eq!(output["secretCount"], 3);
    assert_eq!(output["displayName"], "visible");
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "camel-access-secret",
        "camel-refresh-secret",
        "camel-private-secret",
        "camel-x-api-secret",
        "camel-api-secret",
        "camel-client-secret",
        "visible-key-name",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret} in {text}");
    }
}

#[test]
fn tool_output_sanitizer_redacts_urls_with_unmatched_closing_delimiters() {
    let cases = [
        "https://x/?p=a]b&session=TOPSECRET",
        "https://x/?p=[a)]&session=TOPSECRET",
        "https://x/?p=[a'b]&session=TOPSECRET",
        "https://x/?p=[a}b]&session=TOPSECRET",
    ];
    for case in cases {
        let output = sanitize_tool_output(json!({"url": case}));
        let text = output["url"].as_str().expect("url");
        assert!(
            !text.contains("TOPSECRET"),
            "leaked session for {case}: {text}"
        );
        assert!(
            text.contains("session="),
            "session truncated for {case}: {text}"
        );
    }
    let wrapped = sanitize_tool_output(json!({
        "bracket": "[https://x/?a=1] trailing",
        "paren": "(https://x/?a=1), next",
        "quote": "'https://x/?a=1' done",
    }));
    assert!(
        wrapped["bracket"]
            .as_str()
            .expect("bracket")
            .ends_with("] trailing")
    );
    assert!(
        wrapped["paren"]
            .as_str()
            .expect("paren")
            .ends_with("), next")
    );
    assert!(
        wrapped["quote"]
            .as_str()
            .expect("quote")
            .ends_with("' done")
    );
}

#[test]
fn tool_output_sanitizer_skips_consecutive_url_closers_and_preserves_outer_punctuation() {
    let cases = [
        "https://x/?p=a]]&session=TOPSECRET",
        "https://x/?p=a]]b&session=TOPSECRET",
        "https://x/?p=a])b&session=TOPSECRET",
    ];
    for case in cases {
        let output = sanitize_tool_output(json!({"url": case}));
        let text = output["url"].as_str().expect("url");
        assert!(
            !text.contains("TOPSECRET"),
            "leaked session for {case}: {text}"
        );
        assert!(
            text.contains("session="),
            "session truncated for {case}: {text}"
        );
    }
    let wrapped = sanitize_tool_output(json!({
        "bracket": "[https://x/?a=1]] trailing",
        "paren": "([https://x/?a=1]), next",
        "angle": "https://x/?a=1]]<tag>",
        "single_angle": "'https://x/?a=1'<tag>",
    }));
    let bracket = wrapped["bracket"].as_str().expect("bracket");
    assert!(bracket.ends_with("]] trailing"), "{bracket}");
    let paren = wrapped["paren"].as_str().expect("paren");
    assert!(paren.ends_with("), next"), "{paren}");
    let angle = wrapped["angle"].as_str().expect("angle");
    assert!(angle.ends_with("]]<tag>"), "{angle}");
    let single_angle = wrapped["single_angle"].as_str().expect("single_angle");
    assert!(single_angle.ends_with("'<tag>"), "{single_angle}");
}

#[test]
fn tool_output_sanitizer_handles_100kb_consecutive_url_closers_linearly() {
    let payload = format!(
        "https://x/?p=a{}b&session=TOPSECRET",
        "]".repeat(100 * 1024)
    );
    let started = std::time::Instant::now();
    let output = sanitize_tool_output(json!({"url": payload}));
    let elapsed = started.elapsed();
    let budget_ms = if cfg!(debug_assertions) { 100 } else { 20 };
    assert!(
        elapsed < std::time::Duration::from_millis(budget_ms),
        "100 KB consecutive URL closers sanitization took {elapsed:?} (budget {budget_ms} ms)"
    );
    let text = output["url"].as_str().expect("url");
    assert!(!text.contains("TOPSECRET"), "secret leaked: {text}");
    assert_eq!(
        text,
        omni_core::REDACTED,
        "oversized URL should collapse to sentinel"
    );
}

#[test]
fn tool_output_sanitizer_redacts_irregular_casing_unicode_prefixes_and_key_count() {
    let input = json!({
        "APIkey": "irregular-secret-1",
        "AUTHkey": "irregular-secret-2",
        "PASSkey": "irregular-secret-3",
        "tokeN": "irregular-secret-4",
        "secreT": "irregular-secret-5",
        "keY": "irregular-secret-6",
        "apikeY": "irregular-secret-7",
        "用户Token": "irregular-secret-8",
        "éToken": "irregular-secret-9",
        "keyCount": 42,
        "displayName": "visible"
    });
    let output = sanitize_tool_output(input);
    for key in [
        "APIkey",
        "AUTHkey",
        "PASSkey",
        "tokeN",
        "secreT",
        "keY",
        "apikeY",
        "用户Token",
        "éToken",
    ] {
        assert_eq!(output[key], omni_core::REDACTED, "{key} must be redacted");
    }
    assert_eq!(output["keyCount"], 42);
    assert_eq!(output["displayName"], "visible");
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "irregular-secret-1",
        "irregular-secret-2",
        "irregular-secret-3",
        "irregular-secret-4",
        "irregular-secret-5",
        "irregular-secret-6",
        "irregular-secret-7",
        "irregular-secret-8",
        "irregular-secret-9",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret} in {text}");
    }
}

#[test]
fn tool_output_sanitizer_redacts_embedded_urls_paths_and_device_keys() {
    let input = json!({
        "description": "see https://user:pass@cdn.example.com/private-token/archive?token=query-secret&name=ok#frag-secret for details",
        "error": "failed at /Users/alice/Library/Application Support/secret.db and C:\\Users\\alice\\AppData\\secret.txt",
        "page_url": "https://api.example.com/bot123:secret/send?chat_id=1&key=abc-secret",
        "device_key": "bark-device-secret",
        "passkey": "pass-secret",
        "access-key": "access-secret",
        "file_path": "/tmp/secret/audio.wav",
        "nested": {
            "message": "GET https://user:pw@host.example:8443/encoded%2Fsecret/end?api_key=embedded-key HTTP/1.1"
        }
    });
    let output = sanitize_tool_output(input);
    assert_eq!(output["device_key"], "[REDACTED]");
    assert_eq!(output["passkey"], "[REDACTED]");
    assert_eq!(output["access-key"], "[REDACTED]");
    assert_eq!(output["file_path"], "[REDACTED]");
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "user:pass",
        "private-token",
        "query-secret",
        "frag-secret",
        "/Users/alice",
        "C:\\\\Users\\\\alice",
        "bark-device-secret",
        "pass-secret",
        "access-secret",
        "bot123:secret",
        "abc-secret",
        "user:pw",
        "encoded%2Fsecret",
        "embedded-key",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret} in {text}");
    }
    let description = output["description"].as_str().expect("description");
    assert!(
        description.contains("https://cdn.example.com/"),
        "{description}"
    );
    assert!(!description.contains("cdn.example.com/private-token"));
    assert!(
        output["page_url"]
            .as_str()
            .expect("url")
            .starts_with("https://api.example.com/")
    );
    let message = output["nested"]["message"].as_str().expect("message");
    assert!(
        message.starts_with("GET https://host.example:8443/"),
        "{message}"
    );
    assert!(message.contains("HTTP/1.1"), "{message}");
}

#[test]
fn tool_output_sanitizer_redacts_api_key_headers_and_spaced_host_paths() {
    let input = json!({
        "header": "X-API-Key: header-secret",
        "query": "api-key=query-secret",
        "inline": "x-api-key=another-secret",
        "upper": "API-KEY: upper-secret",
        "json": "{\"X-API-Key\": \"json-secret\"}",
        "backtick": "error `/home/alice/My Documents/secret.txt`",
        "paren": "open (C:\\Users\\alice\\My Documents\\secret.txt)",
        "unquoted": "db at /Users/alice/Library/Application Support/secret.db",
        "home": "home ~/Library/Application Support/secret.db",
        "unicode": "/用户/alice/秘密.txt",
        "safe": "visible"
    });
    let output = sanitize_tool_output(input);
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "header-secret",
        "query-secret",
        "another-secret",
        "upper-secret",
        "json-secret",
        "My Documents",
        "Application Support",
        "secret.db",
        "秘密.txt",
        "/用户/alice",
        "~/Library",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret} in {text}");
    }
    assert_eq!(output["safe"], "visible");
}

#[test]
fn tool_output_sanitizer_redacts_spaced_urls_curly_quotes_and_unc_paths() {
    let input = json!({
        "file_url": "file:///Users/alice/My Documents/pathsecret.txt",
        "https_url": "https://example.com/Users/alice/My Documents/pathsecret.txt",
        "upper_url": "HTTPS://example.com/Users/alice/My Documents/pathsecret.txt",
        "smb_url": "smb://server/share/My Documents/pathsecret.txt",
        "ssh_url": "ssh://user:pwsecret@host/My Documents/pathsecret.txt",
        "unc": "//server/share/My Documents/pathsecret.txt",
        "curly_double": "“/Users/alice/My Documents/pathsecret.txt”",
        "curly_single": "‘/Users/alice/O'Brien/My Documents/pathsecret.txt’",
        "escaped": "\"/Users/alice/My \\\"Documents\\\"/pathsecret.txt\"",
        "single_apostrophe": "'/Users/alice/O'Brien/pathsecret.txt'",
        "comma": "/Users/alice/My Documents/part,2/pathsecret.txt",
        "semicolon": "/Users/alice/My Documents/part;2/pathsecret.txt",
        "safe": "visible"
    });
    let output = sanitize_tool_output(input);
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "My Documents",
        "pathsecret",
        "O'Brien",
        "pwsecret",
        "part,2",
        "part;2",
        "server/share",
    ] {
        assert!(!text.contains(secret), "secret leaked: {secret} in {text}");
    }
    assert_eq!(output["safe"], "visible");
}

#[test]
fn tool_output_sanitizer_handles_one_mib_slash_space_payload_quickly() {
    let payload = "/ ".repeat(512 * 1024);
    let started = std::time::Instant::now();
    let output = sanitize_tool_output(json!({"payload": payload.clone()}));
    let elapsed = started.elapsed();
    let budget_ms = if cfg!(debug_assertions) { 50 } else { 10 };
    assert!(
        elapsed < std::time::Duration::from_millis(budget_ms),
        "1 MiB slash/space sanitization took too long: {elapsed:?} (budget {budget_ms} ms)"
    );
    let sanitized = output["payload"].as_str().expect("payload");
    assert_eq!(sanitized.len(), payload.len());
}

#[test]
fn tool_output_sanitizer_preserves_trailing_sentences_after_unquoted_paths_and_urls() {
    let input = json!({
        "message": "failed at /Users/alice/My Documents/part,2/secret.txt end",
        "unc": "//fileserver/private/share/Movie.mkv trailing sentence",
        "file": "file:///Users/alice/My Documents/secret.txt trailing sentence",
        "https": "https://example.com/Users/alice/My Documents/secret.txt trailing sentence"
    });
    let output = sanitize_tool_output(input);
    assert_eq!(output["message"], "failed at [REDACTED] end");
    assert_eq!(output["unc"], "[REDACTED] trailing sentence");
    for (key, expected_suffix) in [
        ("file", " trailing sentence"),
        ("https", " trailing sentence"),
    ] {
        let text = output[key].as_str().expect("sanitized URL");
        assert!(text.ends_with(expected_suffix), "{key}: {text}");
        assert!(!text.contains("Documents"), "{key}: {text}");
        assert!(!text.contains("secret.txt"), "{key}: {text}");
        assert!(!text.contains("Users/alice"), "{key}: {text}");
    }
}

#[test]
fn tool_output_sanitizer_matches_sensitive_keys_by_word_segment() {
    let input = json!({
        "title": "Movie",
        "token_count": 42,
        "secret_count": 3,
        "secretary": "alice",
        "key": "business-value",
        "api_key": "v1",
        "x_api_key": "v2",
        "device_key": "v3",
        "access_key": "v4",
        "signing_key": "v5",
        "access_token": "v6",
        "client_secret": "v7",
        "secret": "v8",
        "token": "v9",
        "passwd": "v10",
        "cookie": "v11",
        "passkey": "v12",
        "apikey": "v13",
        "authorization": "v14",
        "credential": "v15",
        "private": true,
        "private_key": "v17"
    });
    let output = sanitize_tool_output(input);
    assert_eq!(output["title"], "Movie");
    assert_eq!(output["token_count"], 42);
    assert_eq!(output["secret_count"], 3);
    assert_eq!(output["secretary"], "alice");
    assert_eq!(output["private"], true);
    for key in [
        "key",
        "api_key",
        "x_api_key",
        "device_key",
        "access_key",
        "signing_key",
        "access_token",
        "client_secret",
        "secret",
        "token",
        "passwd",
        "cookie",
        "passkey",
        "apikey",
        "authorization",
        "credential",
        "private_key",
    ] {
        assert_eq!(output[key], "[REDACTED]", "{key} must stay redacted");
    }
}

#[test]
fn tool_output_sanitizer_redacts_compound_credential_roots_without_short_word_false_positives() {
    let input = json!({
        "mytoken": "SECRET_TOKEN",
        "clientsecret": "SECRET_CLIENT",
        "dbpassword": "SECRET_DB",
        "csrftoken": "SECRET_CSRF",
        "cookiecloud": "SECRET_COOKIE",
        "myauthkey": "SECRET_AUTHKEY",
        "servicecredential": "SECRET_CREDENTIAL",
        "monkey": "visible-monkey",
        "keyboard": "visible-keyboard",
        "author": "visible-author",
        "bypass": "visible-bypass",
        "design": "visible-design",
        "assign": "visible-assign",
        "opinion": "visible-opinion",
        "somebody": "visible-somebody",
        "secretary": "visible-secretary",
        "tokenizer": "visible-tokenizer",
        "secretive": "visible-secretive",
        "cookiecutter": "visible-cookiecutter",
        "token_count": 42,
        "TOKENCOUNT": 43,
        "secretCount": 7,
        "keyCount": 3
    });
    let output = sanitize_tool_output(input);
    for key in [
        "mytoken",
        "clientsecret",
        "dbpassword",
        "csrftoken",
        "cookiecloud",
        "myauthkey",
        "servicecredential",
    ] {
        assert_eq!(output[key], omni_core::REDACTED, "{key} must be redacted");
    }
    for (key, expected) in [
        ("monkey", "visible-monkey"),
        ("keyboard", "visible-keyboard"),
        ("author", "visible-author"),
        ("bypass", "visible-bypass"),
        ("design", "visible-design"),
        ("assign", "visible-assign"),
        ("opinion", "visible-opinion"),
        ("somebody", "visible-somebody"),
        ("secretary", "visible-secretary"),
        ("tokenizer", "visible-tokenizer"),
        ("secretive", "visible-secretive"),
        ("cookiecutter", "visible-cookiecutter"),
    ] {
        assert_eq!(output[key], expected, "{key} must stay visible");
    }
    assert_eq!(output["token_count"], 42);
    assert_eq!(output["TOKENCOUNT"], 43);
    assert_eq!(output["secretCount"], 7);
    assert_eq!(output["keyCount"], 3);
    let text = serde_json::to_string(&output).expect("serialize");
    for secret in [
        "SECRET_TOKEN",
        "SECRET_CLIENT",
        "SECRET_DB",
        "SECRET_CSRF",
        "SECRET_COOKIE",
        "SECRET_AUTHKEY",
        "SECRET_CREDENTIAL",
    ] {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }
}

#[test]
fn tool_output_sanitizer_distinguishes_private_flags_from_private_payloads() {
    let output = sanitize_tool_output(json!({
        "private": "SECRET",
        "isPrivate": true,
        "private_data": {"nested": "SECRET"},
        "private_list": ["SECRET"]
    }));
    assert_eq!(output["private"], omni_core::REDACTED);
    assert_eq!(output["isPrivate"], true);
    assert_eq!(output["private_data"], omni_core::REDACTED);
    assert_eq!(output["private_list"], omni_core::REDACTED);
    let text = serde_json::to_string(&output).expect("serialize");
    assert!(!text.contains("SECRET"), "leaked SECRET: {text}");

    let flags = sanitize_tool_output(json!({
        "private": true,
        "isPrivate": false,
        "private_null": null
    }));
    assert_eq!(flags["private"], true);
    assert_eq!(flags["isPrivate"], false);
    assert!(flags["private_null"].is_null());

    for flag in [true, false] {
        let credential_flag = sanitize_tool_output(json!({"private_key": flag}));
        assert_eq!(
            credential_flag,
            json!({"private_key": omni_core::REDACTED}),
            "private_key boolean must be redacted"
        );
    }

    let output = sanitize_tool_output(json!({"private": "SECRET", "isPrivate": true}));
    assert_eq!(output["private"], omni_core::REDACTED);
    assert_eq!(output["isPrivate"], true);
}

#[test]
fn tool_output_sanitizer_scales_linearly_on_adversarial_one_mib_inputs() {
    let budget_ms = if cfg!(debug_assertions) { 50 } else { 10 };
    let cases = [
        ("escaped_quotes", "\\\"".repeat(512 * 1024)),
        ("quotes", "\"".repeat(1024 * 1024)),
        ("https", "https://".repeat(128 * 1024)),
        ("api_key", "api_key:".repeat(128 * 1024)),
    ];
    for (name, payload) in cases {
        assert_eq!(payload.len(), 1024 * 1024, "{name} payload size");
        let started = std::time::Instant::now();
        let output = sanitize_tool_output(json!({"payload": payload}));
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(budget_ms),
            "{name} 1 MiB sanitize took {elapsed:?} (budget {budget_ms} ms)"
        );
        assert!(output["payload"].is_string(), "{name} output");
    }
}
