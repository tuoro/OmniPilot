# Milestone PR #10 — Phase 6: Music Library, Pure Native MCP Server & Pure-Rust Modules

## 1. Scope Delivered
- **Database Migration (`0008_music_mcp_modules.sql`)**: 5 minimal normalized tables (`mcp_api_keys`, `mcp_audit_logs` with `authenticated` quota isolation, `builtin_modules`, `notification_channels`, `webhooks`), unified INTEGER Unix-second timestamps, `CredentialVault` AEAD encryption at rest for all secrets/configs/webhook URLs, SHA-256 hashed MCP keys (plaintext returned once on creation).
- **`crates/omni-music` (Zero Idle RAM / Lazy-Loaded)**:
  - Pure-Rust `lofty` audio tagging (`.flac`/`.mp3`/`.m4a`/`.opus`/`.ogg`/`.wav`) with bounded `ParseOptions` allocation cap, cover-art decode skip on scan, 32 MiB atomic temp-file tag write-back (`O_CREAT|O_EXCL` + `sync_all` + atomic rename), directory entry/total-byte budgets, parent-chain symlink escape rejection, `O_NOFOLLOW` + `(dev, ino)` verification for Copy/Hardlink/Move, Windows reserved-name & `/` tag sanitization (`AC/DC`), process-global `Semaphore(2)` blocking I/O isolation.
  - MusicBrainz (strict 1 req/s bounded 8-waiter queue + single-flight) and TheAudioDB (percent-encoded key + credential-fingerprint cache isolation) async scrapers with base URL validation, DNS-pinned SSRF defense, and hot reconfiguration on `music.*` setting changes.
- **`crates/omni-agent` (Pure Native Rust MCP Server — Zero Built-in LLM Client/Chat Proxy)**:
  - Streamable HTTP JSON-RPC 2.0 endpoint (`POST /api/v1/mcp`, 256 KiB hard cap incl. chunked, 64×256 bounded sharded token-bucket rate limiter protecting throttled buckets from eviction).
  - Constant-time SHA-256 Bearer auth checking key active/expiry AND live owner `is_active`, 9 typed scopes + 9 typed tools (`recognize_media`, `search_media`, `search_torrents`, `list_downloads`, `submit_download`, `list_subscriptions`, `create_subscription`, `list_transfers` [superuser], `search_music`).
  - Authenticated/anonymous audit quota isolation (4500/500), FK-resilient audit degradation (`key_id`/`user_id` fallback), linear O(n) output/path/URL/credential sanitizer (< 3 ms on 1 MiB adversarial payloads).
- **`crates/omni-plugin` (100% Pure Rust Built-in Toggleable Modules + Notifications + Webhooks — Zero Python / Zero QuickJS)**:
  - 5 toggleable built-in modules (`site_checkin`, `site_stats_sync`, `notifications`, `media_refresh` with debounced coalescing + `Lagged` compensation, `subtitle_fetch` in `spawn_blocking` with non-overwriting atomic write & Windows reserved-name defense), all disabled by default (0 idle tasks / 0 idle RAM).
  - Multi-channel notifications (`telegram`, `wecom`, `bark`, `webhook`) and HMAC-SHA256 signed `WebhookDispatcher` (`X-OmniPilot-Signature: sha256=<hex>`) over DNS-pinned `.no_proxy()` + `Policy::none()` SSRF-safe HTTP with unified end-to-end deadlines.
  - `Arc<Inner>` `ModuleRuntime` with drop-only-on-inner, per-module single-flight shared by periodic loop and `run_now`, targeted webhook listener sync without disturbing pending debounces, and bounded 5s + 2s abort drain shutdown.

## 2. Adversarial Red-Team & Independent PM Verification
- **5 isolated `read-only` Red-Team rounds** (`CARGO_TARGET_DIR=/tmp/omnipilot-p6rt*-target`, all temp artifacts cleaned):
  - Round 1: 0 Critical, 13 Majors identified & fixed (audit flood isolation, FK degradation, URL path & Bark `device_key` redaction, 2 MB WAV scan OOM, 128 MiB in-place write risk, unified HTTP deadlines, MusicBrainz bounded queue/single-flight, CRUD reload vs debounce, `Lagged` compensation, JoinSet worker tracking, music SSRF/hot-reload, symlink TOCTOU).
  - Round 2–4: Closed remaining 3 Majors (parent symlink chain, Hardlink/Move `(dev, ino)` verification, O(n²) `to_ascii_lowercase` & `\"` quote scanning bombs, trailing-sentence preservation, partial-refill bucket protection) + all Minors.
  - Round 5: **PASS (0 Critical, 0 Major)**; 1 MiB adversarial redaction inputs verified at **0.25–2.97 ms** release.
- **Gemini Independent Gates**:
  - `cargo fmt --all -- --check`: PASS
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS (0 warnings)
  - `cargo test --workspace`: **721 passed, 0 failed, 0 ignored**
  - Pure-Rust release RSS benchmark (`--rounds 6 --warmup-rounds 2 --steady-budget-mb 32 --peak-budget-mb 35`):
    - Steady end-of-round RSS: **30.92 → 31.55 MB** (+640 KB total, flattening to +16 KB/round)
    - Malicious runtime peak RSS: **32.00 MB** (well within 35 MB idle / 80 MB peak SLA)
  - Hygiene: 0 `.py` files, 0 `unsafe`, 0 `.unwrap()`, 0 QuickJS/WASM/LLM clients.
