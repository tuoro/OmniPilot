# OmniPilot

High-performance, ultra-low-memory Rust rewrite of MoviePilot v3 (Media, Music & AI Agent / MCP).

## Goals

- **Ultra-low memory footprint**: Target ≤ 35 MB idle RSS, bounded `moka` caches, `mimalloc` global allocator.
- **High throughput**: Zero-backtracking media filename recognition (`regex` + `aho-corasick`), native async I/O (`tokio` + `axum` + `sqlx`).
- **Full v3 parity**: Aligned with MoviePilot v3 REST API contract (`/api/v1`), covering media search/scrape/download, organization/subscriptions, music library, AI Agent & MCP, and lightweight plugins.

## License

Licensed under [GNU General Public License v3.0](LICENSE).
