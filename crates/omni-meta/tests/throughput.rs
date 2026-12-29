//! Release throughput benchmark for the recognition engine.
//!
//! Run with:
//! `cargo test -p omni-meta --release --test throughput -- --nocapture`
//!
//! The dataset is every non-path title in the upstream golden corpus. The
//! benchmark reuses those real titles for enough iterations to be stable and
//! asserts a single-core rate of at least 50,000 titles/second in release.

use std::collections::BTreeSet;
use std::time::Instant;

use omni_meta::{CustomWordRules, recognize_title};
use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/metainfo_golden_cases.json");

fn dataset() -> Vec<(String, String)> {
    let root: Value = serde_json::from_str(FIXTURE).expect("fixture must be valid JSON");
    let cases = root["cases"].as_array().expect("cases array");
    let mut seen = BTreeSet::new();
    let mut titles = Vec::new();
    for case in cases {
        if case["is_path"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(title) = case["input"]["title"].as_str() else {
            continue;
        };
        if title.is_empty() {
            continue;
        }
        let subtitle = case["input"]["subtitle"].as_str().unwrap_or("");
        let key = (title.to_string(), subtitle.to_string());
        if seen.insert(key.clone()) {
            titles.push(key);
        }
    }
    titles
}

#[test]
fn release_throughput() {
    let titles = dataset();
    assert!(
        titles.len() >= 150,
        "expected a substantial real-title dataset, got {}",
        titles.len()
    );
    let rules = CustomWordRules::empty();

    // Warm up caches (lazy regexes, Aho-Corasick automaton, etc.).
    for _ in 0..2 {
        for (title, subtitle) in &titles {
            let _ = recognize_title(title, subtitle, &rules);
        }
    }

    let iterations: usize = if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
    let start = Instant::now();
    let mut checksum = 0usize;
    let mut done = 0usize;
    while done < iterations {
        for (title, subtitle) in &titles {
            if done >= iterations {
                break;
            }
            let meta = recognize_title(title, subtitle, &rules);
            checksum = checksum.wrapping_add(meta.name.len() + meta.year.len());
            done += 1;
        }
    }
    let elapsed = start.elapsed();
    let rate = iterations as f64 / elapsed.as_secs_f64();
    println!(
        "throughput: {} titles from corpus, {} parses in {:?} => {:.0} titles/sec (single core), checksum={}",
        titles.len(),
        iterations,
        elapsed,
        rate,
        checksum
    );

    if cfg!(debug_assertions) {
        println!("debug build: rate threshold is enforced only in release");
    } else {
        assert!(
            rate >= 50_000.0,
            "release throughput {:.0} titles/sec is below the 50,000 titles/sec gate",
            rate
        );
    }
    assert!(checksum > 0);
}
