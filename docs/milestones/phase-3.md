# Phase 3：站点配置、流式聚合搜索与可解释评分引擎

分支：`feat/m3-site-search`（P0 核心里程碑 #2）。本阶段在保持 Phase 0/1/2
既有 API、鉴权、缓存与黄金识别测试不变的前提下，新增站点配置/统计持久化、
多协议 PT/BT 站点索引器、纯 Rust CookieCloud、高并发流式聚合搜索、确定性
评分与去重、有界搜索/种子缓存，以及 `/api/v1/site`、`/api/v1/search`、
`/api/v1/torrent` 路由。

## 交付模块

### 1. `mp-storage`

- 新增迁移 [0003_sites_and_search.sql](../crates/mp-storage/migrations/0003_sites_and_search.sql)：
  `site`（22 列，含 `ix_site_domain`、`ix_site_active_pri`）与
  `sitestatistic`（8 列，`ux_sitestatistic_domain` 唯一索引）。
- 新增 [site.rs](../crates/mp-storage/src/site.rs)：`SiteRecord` / `NewSite` /
  `SitePatch` / `SiteRepo`。`rss`、`cookie`、`apikey`、`token` 在自定义 `Debug`
  与 `Serialize` 中一律输出 `[REDACTED]`/`null`；`update` 用单条原子 `UPDATE`
  实现凭据 `None=保持 / Some(None)=清空 / Some(Some)=写入`，避免读改写竞态；
  `update_priorities` 与 `sync_cookies_by_domain` 在事务内批量执行。
- 新增 [site_statistic.rs](../crates/mp-storage/src/site_statistic.rs)：
  `record_outcome` 原子累计成功/失败、更新平均 `seconds`、`lst_state` 与
  `lst_mod_date`，`note` JSON 仅保留最近 20 条耗时采样（`MAX_STAT_SAMPLES=20`）。
- 新增无 chrono 的 UTC 时间辅助 [clock.rs](../crates/mp-storage/src/clock.rs)。

### 2. `mp-clients`

- 扩展 [http.rs](../crates/mp-clients/src/http.rs)：新增 `ProviderKind::Site`、
  `SiteHttpRequest` / `SiteHttpResponse` 与 `HttpClient::site_get`；沿用
  `rustls`、gzip/brotli、4 MiB 流式上限、同源且禁止 HTTPS→HTTP 降级的重定向；
  错误统一 `without_url()` + 精确 secret 脱敏。`SiteHttpRequest` 与
  `SiteHttpResponse` 的自定义 `Debug` 不输出 URL 查询串、Cookie、API Key、
  Token、额外请求头值与响应体。
- 新增 [site_control.rs](../crates/mp-clients/src/site_control.rs)：
  `SiteControlRegistry`（moka `max_capacity=512`、30 分钟 idle TTL）按站点隔离
  熔断器（复用 Phase 2 epoch+RAII `CircuitBreaker`）、站点并发信号量（4）与
  `SiteRateLimiter`。限流器在 `std::sync::Mutex` 短临界区内计算等待时间，绝不
  持锁 `.await`；窗口时间戳硬上限 1024；异步 `acquire` 在锁外睡眠，等待受请求
  deadline 约束，超时返回 `RateLimited { retry_after_ms }`。
- 新增 [url_safety.rs](../crates/mp-clients/src/url_safety.rs)：
  `validate_site_url` / `resolve_site_url` 拒绝 `javascript:`、`file:`、`data:`、
  URL userinfo、控制字符、跨主机与 HTTPS→HTTP 降级。
- 新增 [cookiecloud.rs](../crates/mp-clients/src/cookiecloud.rs)：纯 Rust
  `aes` + `cbc` + `md-5` 实现 CryptoJS/OpenSSL `Salted__` + MD5 EVP_BytesToKey +
  AES-256-CBC + PKCS7 严格去填充；`md5("{uuid}-{password}")[..16]` 密钥派生；
  过期过滤、黑名单、Cloudflare-only 组过滤与域名归组；`CookieCloudSync` 自定义
  `Debug` 不输出 Cookie 值。
- 新增 [site_indexer.rs](../crates/mp-clients/src/site_indexer.rs)：
  `SiteIndexer` 统一路由与三种纯 Rust 解析器：
  - NexusPHP/HTML（`scraper`，支持 `site.note.selectors` CSS 覆盖；默认只选择
    顶层 `table.torrents` 行，避免嵌套 `table.torrentname` 行重复）；
  - RSS 2.0 / Atom / Torznab（`quick-xml` 事件流，不构建完整 DOM，支持
    `torznab:attr` 的 seeders/peers/size/volume factors/imdb/grabs/magneturl）；
  - JSON API（Unit3D `data[].attributes`、Gazelle 风格与 `site.note.mapping`
    自定义路径）。
  所有解析器单页硬上限 `MAX_TORRENTS_PER_SITE_PAGE = 500`，字段长度裁剪，
  非法输入返回错误不 panic；`test_site` 检测登录重定向/登录页特征并记录
  `SiteStatistic`。

### 3. `mp-engine`

- 新增 `src/search/`：
  - [types.rs](../crates/mp-engine/src/search/types.rs)：`TorrentInfo`（v3 字段，
    不含 `site_cookie`/`site_ua`）、`SearchContext`、`ScoreBreakdown`、
    `SearchSourcePage`、`SearchDiagnostics`、`SearchStreamEvent` 等。
    `SearchContext` 的大字段（`meta_info`/`media_info`/`torrent_info`/
    `score_breakdown`）使用 `Box`，结构体内联大小由 **1864 B 降至 144 B**。
  - [scorer.rs](../crates/mp-engine/src/search/scorer.rs)：确定性评分
    （分辨率、片源、HDR、语言/字幕、促销、做种健康度、站点优先级、H&R 惩罚），
    输出可解释 `ScoreBreakdown` 明细与固定顺序 reasons。
  - [dedup.rs](../crates/mp-engine/src/search/dedup.rs)：按 infohash、规范化
    enclosure URL、`(domain, normalized_title, size)` 三级键去重，保留高分条目。
  - [cache.rs](../crates/mp-engine/src/search/cache.rs)：`SearchResultCache`
    （moka sync，4 MiB 字节上限、单条 256 KiB、TTL 15 分钟、按 `user_id` 隔离）；
    `TorrentCache`（4 MiB 字节上限、硬条目上限 2000、TTL 1 小时，键
    `(domain, sha256_hex(title + description + enclosure))`）。种子条目以紧凑
    投影 + 单块 JSON 载荷存储，并对真实条目叠加保守的 moka/分配器开销计权；
    写入前处理 moka 待定任务，避免高频搜索的旧值滞留。
  - [engine.rs](../crates/mp-engine/src/search/engine.rs)：`SearchEngine` 使用
    `FuturesUnordered` 并发扇出（单次搜索 `Semaphore(8)`、站点超时
    `clamp(3, 60)s`），无生产代码 `tokio::spawn`；慢站/超时/熔断/限流/HTTP 500/
    解析失败只影响该站诊断并记录统计，快站结果立即以 `SiteResults` 事件产出；
    丢弃 `SearchStream` 即取消全部在途站点 future。支持 `site.filter` 安全正则
    编译（1 MiB `size_limit`/`dfa_size_limit`，非法/超限告警跳过）、
    `search_title`/`search_media`/`browse_site`/`test_site`/`reidentify_torrent`。
  - 精确媒体搜索使用 `MediaScraper::detail` 获取目标，生成标题/原名/季号关键词，
    按媒体类型、标题标准化/相似度、年份（电影 ±1 年）、季数、IMDb ID 判定
    `media_info_is_target`/`match_status`/`match_reason`，并记录拒绝原因诊断。

### 4. `mp-server`

- `AppState` 增加 `sites`、`site_stats`、`http`、`search`、`sse_semaphore(16)`；
  站点搜索与 `MediaScraper` 复用同一 `HttpClient`（同一连接池/TLS 配置）。
- 新增 [api/site.rs](../crates/mp-server/src/api/site.rs)、
  [api/search.rs](../crates/mp-server/src/api/search.rs)、
  [api/torrent.rs](../crates/mp-server/src/api/torrent.rs)，路由挂载于 `/api/v1`：
  - Site：`GET/POST/PUT /site/`、`GET /site/rss`、`GET /site/statistic`、
    `GET /site/statistic/{*site_url}`、`GET /site/domain/{site_url}`、
    `GET /site/test/{site_id}`、`GET /site/resource/{site_id}`、
    `GET/DELETE /site/{site_id}`、`POST /site/priorities`、
    `POST /site/cookie/{site_id}/set`、`GET/POST /site/cookiecloud`。
  - Search：`GET /search/title`、`GET /search/title/stream`、
    `GET /search/media/{media_id}`、`GET /search/media/{media_id}/stream`、
    `GET /search/last`、`GET /search/last/context`。
  - Torrent：`GET/DELETE /torrent/cache`、
    `DELETE /torrent/cache/{domain}/{torrent_hash}`、
    `POST /torrent/cache/reidentify/{domain}/{torrent_hash}`。
- 非超管 `GET /site/` 仅返回启用站点 `SiteOption{id,name,is_active}`；超管返回
  脱敏 `SiteRecord`；`PUT /site/` 对缺失/null/空串/`[REDACTED]` 凭据保持原值；
  SSE 端点仅接受 `ResourceAuth` Cookie，Bearer-only 返回 401；SSE 满载返回
  429 + `Retry-After`；所有校验错误返回 422 `ValidationIssue[]`。

## 五大内存与防泄漏红线证明

| 红线 | 代码落点 | 测试/实测证据 |
|---|---|---|
| 零无界集合 | `SiteControlRegistry` moka 512 + 30min TTI；限流窗口 1024；统计 ring 20；搜索缓存 4MiB/单条 256KiB/15min；种子缓存 4MiB/2000 条/1h；解析单页 500 条 | storage ring 100 次仅 20 条；clients 限流窗口与 registry 驱逐；engine 缓存容量/字节/TTL/硬上限测试；parsers 501 条截断测试 |
| 有界并发 | 站点信号量(4) → 全局 `ProviderKind::Site`(8) 顺序；单次搜索 `Semaphore(8)`；全局 SSE `Semaphore(16)` | clients 并发峰值≤4 测试；server SSE 16 permit 饱和返回 429 测试 |
| 流式优先与硬上限 | reqwest `bytes_stream` 4 MiB；quick-xml 事件流；解析器 500 条 + 字段裁剪；`SearchContext` Box 化；缓存紧凑 JSON 载荷 | `MAX_RESPONSE_BYTES` 超限测试；XML/HTML/JSON 500 条上限测试；`SearchContext` 144 B |
| 生命周期受控 | 生产新增路径无 `tokio::spawn`；引擎用 `FuturesUnordered`；SSE body 直接驱动 `SearchStream`；无持锁 `.await` | engine drop 取消慢站 TCP EOF 测试；server 断开后慢站 active 归零 + permit 恢复测试 |
| 稳态 RSS | `scripts/phase3_rss.py` 对 release 二进制执行 6 轮多站并发搜索 + SSE + 种子缓存淘汰 + 站点 CRUD | 见下表：峰值 25,136 KB（24.55 MB），round1→round6 增长 496 KB |

### 6 轮稳态 RSS 实测（macOS arm64 release，`mimalloc`，thin LTO，`panic=abort`）

命令：`cargo build --release --bin omnipilot && python3 scripts/phase3_rss.py`

| 轮次 | RSS (KB) | RSS (MB) | 种子缓存条目 |
|---|---:|---:|---:|
| 1 | 24,640 | 24.06 | 897 |
| 2 | 24,640 | 24.06 | 897 |
| 3 | 25,104 | 24.52 | 897 |
| 4 | 25,120 | 24.53 | 897 |
| 5 | 25,136 | 24.55 | 897 |
| 6 | 25,136 | 24.55 | 897 |

- 峰值：**25,136 KB ≈ 24.55 MB**（门禁 ≤ 25 MB = 25,600 KB）。
- round1→round6 增长：**496 KB**（门禁 < 2 MB）。
- 复跑一次：峰值 25,392 KB（24.80 MB），增长 416 KB，同样通过。
- 脚本每轮：12 个并发聚合搜索（3 个协议站点 × 60 条）、3 个并发 SSE 流
  （校验 `start`/`site`/`result`/`done` 事件）、种子缓存查询/单条删除、站点
  CRUD（创建→域名查询→优先级更新→删除），2 轮预热后采样 6 轮。
- 缓存条目稳定在 897（≤2000 硬上限；4 MiB 保守字节预算先于条目上限生效）。

## 安全与凭据隔离证明

- `SiteRecord`/`NewSite`/`SitePatch`、`SiteHttpRequest`、`SiteHttpResponse`、
  `CookieCloudConfig`、`CookieCloudSync` 均自定义 `Debug` 脱敏；错误消息使用
  `without_url()` + `ClientError::redact_secrets` 精确替换原始/URL 编码凭据。
- 测试覆盖：`SiteRecord`/`NewSite`/`SitePatch` Debug 与 Serialize 不含
  cookie/apikey/token/rss；`SiteHttpRequest`/`SiteHttpResponse` Debug 不含
  URL 查询串/响应体凭据；`CookieCloudSync` Debug 不含 Cookie 值；
  CookieCloud 错密/畸形密文拒绝且错误不含密钥；跨源重定向目标服务器请求计数为 0，
  Cookie/Authorization 未泄漏。
- 非超管站点列表仅 `SiteOption`；`PUT /site/` 保留未提交/空/`[REDACTED]`
  凭据；`GET /site/domain` 返回脱敏投影。
- CookieCloud 兼容向量由 OpenSSL 4.1.0 生成并回验（`Salted__` + MD5
  EVP_BytesToKey + AES-256-CBC + PKCS7），另含真实加解密往返、过期过滤、
  错密拒绝、畸形密文防 panic、域名归组/黑名单/Cloudflare 过滤测试。

## 慢站隔离与 SSE 取消实测

- **引擎首包延迟**：`mp-engine/tests/search.rs::stream_yields_fast_site_results_before_slow_site_finishes`
  使用 50 ms 快站与 1.8 s 慢站；断言快站 `SiteResults` 在 **< 700 ms** 到达，
  慢站事件 **≥ 1500 ms** 才完成，且最终两个站点结果都在 `Done` 中。测试通过。
- **SSE 渐进事件**：`mp-server/tests/site_search_api.rs::sse_stream_auth_events_isolation_cancel_and_cap`
  验证仅资源 Cookie 可访问（Bearer-only 401）、事件顺序
  `start → site → result → done`、快站结果先于慢站（慢站 timeout=3s）。
- **客户端提前断开**：同一测试在只收到 `start` 后丢弃 SSE 响应体，慢站 mock
  的 active 计数在 5 s 断言窗口内归零（请求 future 被 Drop 取消），随后
  16 个 SSE permit 全部恢复；另由 engine 的 drop 测试验证慢站 TCP 连接在
  2 s 内看到 EOF。测试通过。
- **SSE 并发上限**：同一测试直接占满 16 个 permit，下一路 SSE 请求返回 429，
  并带 `Retry-After`。

## 验收门禁

| 门禁 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 零差异 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 零警告 |
| `cargo test --workspace` | **393 passed, 0 failed**（37 个测试二进制/文档测试套件） |
| `python3 -m py_compile scripts/phase3_rss.py` | 通过（环境未安装 ruff/black/mypy） |
| `python3 scripts/phase3_rss.py`（release） | 6 轮峰值 25,136 KB，增长 496 KB，PASS |
| `git log` 提交身份 | `tuoro <76653840+tuoro@users.noreply.github.com>` |
| 个人路径/邮箱残留 | `git grep` 检查无个人本地路径与个人邮箱；仓库文件未写入本地路径 |

测试分布（全仓，含 Phase 0/1/2 既有测试）：`mp-core 27`、`mp-meta 44`（黄金
识别测试 100% 通过）、`mp-storage 45`、`mp-clients 166`、`mp-engine 43`、
`mp-server 68`、其余 0；合计 **393**。

Phase 3 新增重点测试：
- `mp-clients/tests/site_parsers.rs` 25 项：NexusPHP/Torznab/Atom/Unit3D/Gazelle/
  自定义 JSON 映射、体积单位、促销/H&R/IMDb、危险链接拒绝、magnet、CSS 覆盖、
  三类解析器 500 条上限、畸形输入、端到端 mock 站点与统计记录。
- `mp-clients/tests/site_http.rs` 14 项：站点请求头/响应元数据、5xx 脱敏与熔断、
  4xx 健康、限流不触发熔断、超时、4 MiB 上限、熔断隔离、真实限流间隔、
  单站并发≤4、同源重定向、跨源重定向阻断防泄密、registry 驱逐、Debug 脱敏。
- `mp-clients/tests/cookiecloud.rs` 12 项：OpenSSL 固定向量、往返、错密、畸形
  base64/前缀/长度/填充、过期/黑名单/Cloudflare 过滤、Debug 脱敏、远端 fetch。
- `mp-engine/tests/search.rs` 13 项 + 30 项单元：慢站不阻塞快站首包、超时/500/
  非法 XML 隔离、drop 取消、评分确定性、去重、媒体标题/年份/季/IMDb 匹配、
  分页、缓存 TTL/字节/硬上限、brief 截断不改哈希、站点过滤非法正则告警、
  重新识别。
- `mp-server/tests/site_search_api.rs` 7 项：站点 CRUD/422 矩阵、非超管投影、
  凭据保留、域名归一化、优先级、Cookie 设置、统计、连通性测试、资源浏览、
  CookieCloud 同步与缺配置、标题/媒体搜索、last/context、SSE 认证/事件/隔离/
  取消/429、种子缓存 CRUD 与重识别。

## 配置面与夹具差异（不把 green 扩大为生产语义证明）

| 轴 | 测试/基准夹具 | 生产默认 / 未覆盖 |
|---|---|---|
| 平台/构建 | macOS arm64 release，mimalloc，thin LTO，panic=abort | 其他架构/分配器/系统页缓存下的 RSS 与行为未知 |
| SQLite | sqlx 0.8.6 bundled SQLite；临时文件库；并发测试 1–2 连接 | 生产 `Database::init(url, 2)`；外部系统 SQLite 版本未验证 |
| 站点协议 | 本地 HTTP mock（HTML/RSS/JSON），部分测试显式 `search_path` | 真实私站 HTTPS、Cloudflare、登录态、分页差异未覆盖；默认 URL 嗅探由 parser 单测覆盖 |
| HTTP/限流 | 本地 loopback；16 全局/8 单源/4 单站；窗口上限 1024 | 真实网络 MTU/代理/TLS 证书、真实时钟漂移、长时窗口未验证 |
| CookieCloud | 本地 mock + OpenSSL 固定向量；固定 30s 超时 | 真实 CookieCloud 服务、HTTPS 证书与大规模 Cookie 数据未验证 |
| 搜索缓存 | 默认 4 MiB/256 KiB/15min 与 4 MiB/2000/1h；RSS 基准走默认 | 多用户长时 TTL 淘汰、极端大结果条目的实际内存未覆盖 |
| 搜索并发 | 单次 `Semaphore(8)`、站点超时 clamp 3–60s；基准 12 并发搜索 + 3 SSE | 真实高延迟站点组合、跨站队头阻塞的长稳压测未覆盖 |
| SSE | 15s KeepAlive；16 permit；测试直接占满 permit | 17 路真实并发连接、反向代理缓冲、HTTP/2 断开语义未验证 |
| 媒体搜索 | 本地 mock TMDB；`DOUBAN_ENABLED=false` | 真实 TMDB/豆瓣 HTTPS 与配额限制未验证 |
| Python 脚本 | `py_compile`；本地 mock 站点与临时 data dir | 环境未安装 ruff/black/mypy；仅作基准驱动，不进入生产运行时 |
