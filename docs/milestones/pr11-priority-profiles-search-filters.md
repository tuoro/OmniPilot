# Milestone PR #11 — Structured Priority Profiles & Unified Search Filtering / Sorting

## 1. Scope Delivered
- **Database Migration (`0009_priority_profiles.sql`) & `PriorityProfileRepo`**:
  - Normalized `priority_profiles` table with partial unique default index (`ux_priority_profiles_default`), 64-profile cap & atomic default switching inside `BEGIN IMMEDIATE` transactions, consistent 16 KiB `rules_json` validation, idempotent default seeding (`Balanced 4K`, `Freeleech First`, `1080p Light`).
  - Added `subscriptions.priority_profile_id` (`ON DELETE SET NULL`) with PATCH double-Option bind/unbind support and transaction-verified existence check.
- **Unified Linear Filter, Scoring & Sort Engine (`omni-engine/src/search/{profile,classify,scorer}.rs`)**:
  - `ResourceFilter`: allowlist/denylist for resolutions, video sources (`remux` explicit token priority), HDR formats, `free_only`, `exclude_hr`, `min_seeders`, `min_size_gb`/`max_size_gb` (fail-closed on unknown `size == 0`), O(n) literal `include_keywords`/`exclude_keywords` (zero regex ReDoS), and `site_ids`.
  - `ScoringWeights` + `CustomScoreRule` (saturating arithmetic, bounded weights & custom keyword/team deltas transparently surfaced in `ScoreBreakdown`).
  - Unified pure-Rust `parse_pubdate_key` (ASCII-guarded against UTF-8 slice panics; RFC 3339/ISO 8601, RFC 2822/HTTP dates, Unix sec/ms; missing/invalid dates always sorted last) and total-order permutation-invariant tie-breaking (`score → seeders → title → site_id → enclosure → page_url`).
  - `SubscriptionService`: fail-closed profile resolution (`bound → default → built-in default`) preventing hard-filter bypass on storage/JSON errors.
- **Route A REST & MCP APIs**:
  - `GET/POST /api/v1/priority-profiles`, `GET/PATCH/DELETE /api/v1/priority-profiles/{id}` (read for authenticated users, write superuser-only, `EmptyQuery` & `#[serde(deny_unknown_fields)]`).
  - Unified filter & sort query parameters across `GET /api/v1/search/last`, `search/title`, `search/media/{source}/{id}`, SSE `/stream`, and MCP `search_torrents`.
  - Zero re-fetch cache filtering: full candidate set is cached before ad-hoc view filtering so `GET /api/v1/search/last?...` re-filters and re-sorts in milliseconds with 0 upstream PT requests.

## 2. Adversarial Red-Team & Independent PM Verification
- **3 isolated `read-only` Red-Team rounds** (`CARGO_TARGET_DIR=/tmp/omnipilot-p11rt*-target`, all temp artifacts cleaned):
  - Round 1: 0 Critical, 4 Majors + 5 Minors fixed (SSE diagnostic alignment, unified RFC 822/ISO/epoch `pubdate` parsing, `size == 0` fail-closed size filter, 10k-comma/empty CSV & bool 422 before upstream, total-order tie-break, `remux` priority, subscription fail-closed).
  - Round 2: Caught non-ASCII UTF-8 byte-slice panic in `parse_pubdate_key` (independently caught by Gemini PM audit too) + multi-site SSE diagnostic accounting → fixed with ASCII guards & regression tests.
  - Round 3: **PASS (0 Critical, 0 Major)**.
- **Gemini Independent Gates**:
  - `cargo fmt --all -- --check`: PASS
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings)
  - `cargo test --workspace`: **764 passed, 0 failed, 0 ignored** (52 test suites)
  - Pure-Rust release RSS benchmark: steady **31.47 → 31.62 MB** (+160 KB growth), malicious peak **32.34 MB** (well within 35 MB idle / 80 MB peak SLA).
  - Hygiene: 0 `.py` files, 0 `unsafe`, 0 `.unwrap()`.
