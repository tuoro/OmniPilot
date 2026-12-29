> **Frozen reference（已归档）**：本文档记录 Route A 重构前的 Phase 3 历史实现与旧契约，不代表当前 API；当前实现见 [PR #5 Route A](../milestones/pr5-route-a.md) 与 [README](../../README.md)。

# Phase 3：站点配置、流式聚合搜索与可解释评分引擎

分支：`feat/m3-site-search`（P0 核心里程碑 #2）。本阶段在保持 Phase 0/1/2
既有 API、鉴权、缓存与黄金识别测试不变的前提下，新增站点配置/统计持久化、
多协议 PT/BT 站点索引器、纯 Rust CookieCloud、高并发流式聚合搜索、确定性
评分与去重、有界搜索/种子缓存，以及 `/api/v1/site`、`/api/v1/search`、
`/api/v1/torrent` 路由。

## 交付模块

### 1. `omni-storage`

- 新增迁移 [0003_sites_and_search.sql](../crates/omni-storage/migrations/0003_sites_and_search.sql)：
  `site`（22 列，含 `ux_site_domain` 唯一索引、`ix_site_active_pri`）与
  `sitestatistic`（8 列，`ux_sitestatistic_domain` 唯一索引）。
  > 迁移兼容性提示：0003 已把旧 `ix_site_domain` 替换为 `ux_site_domain` 唯一
  > 索引。已应用旧版 0003 的数据库会遇到 sqlx checksum 不匹配；旧库若已存在
  > 重复 `site.domain` 也会导致唯一索引创建失败。升级前请备份，先清理重复域名，
  > 再按新迁移重建/迁移；全新数据库不受影响。
- 新增 [site.rs](../crates/omni-storage/src/site.rs)：`SiteRecord` / `NewSite` /
  `SitePatch` / `SiteRepo`。`rss`、`cookie`、`apikey`、`token` 在自定义 `Debug`
  与 `Serialize` 中一律输出 `[REDACTED]`/`null`；`update` 用单条原子 `UPDATE`
  实现凭据 `None=保持 / Some(None)=清空 / Some(Some)=写入`，避免读改写竞态；
  `update_priorities` 与 `sync_cookies_by_domain` 在事务内批量执行。
- 新增 [site_statistic.rs](../crates/omni-storage/src/site_statistic.rs)：
  `record_outcome` 原子累计成功/失败、更新平均 `seconds`、`lst_state` 与
  `lst_mod_date`，`note` JSON 仅保留最近 20 条耗时采样（`MAX_STAT_SAMPLES=20`）。
- 新增无 chrono 的 UTC 时间辅助 [clock.rs](../crates/omni-storage/src/clock.rs)。

### 2. `omni-clients`

- 扩展 [http.rs](../crates/omni-clients/src/http.rs)：新增 `ProviderKind::Site`、
  `SiteHttpRequest` / `SiteHttpResponse` 与 `HttpClient::site_get`；沿用
  `rustls`、gzip/brotli、4 MiB 流式上限、同源且禁止 HTTPS→HTTP 降级的重定向；
  错误统一 `without_url()` + 精确 secret 脱敏。`SiteHttpRequest` 与
  `SiteHttpResponse` 的自定义 `Debug` 不输出 URL 查询串、Cookie、API Key、
  Token、额外请求头值与响应体。
- 新增 [site_control.rs](../crates/omni-clients/src/site_control.rs)：
  `SiteControlRegistry`（moka `max_capacity=512`、30 分钟 idle TTL）按站点隔离
  熔断器（复用 Phase 2 epoch+RAII `CircuitBreaker`）、站点并发信号量（4）与
  `SiteRateLimiter`。限流器在 `std::sync::Mutex` 短临界区内计算等待时间，绝不
  持锁 `.await`；窗口时间戳硬上限 1024；异步 `acquire` 在锁外睡眠，等待受请求
  deadline 约束，超时返回 `RateLimited { retry_after_ms }`。
- 新增 [url_safety.rs](../crates/omni-clients/src/url_safety.rs)：
  `validate_site_url` / `resolve_site_url` 拒绝 `javascript:`、`file:`、`data:`、
  URL userinfo、控制字符、跨主机与 HTTPS→HTTP 降级。
- 新增 [cookiecloud.rs](../crates/omni-clients/src/cookiecloud.rs)：纯 Rust
  `aes` + `cbc` + `md-5` 实现 CryptoJS/OpenSSL `Salted__` + MD5 EVP_BytesToKey +
  AES-256-CBC + PKCS7 严格去填充；`md5("{uuid}-{PASSWORD}")[..16]` 密钥派生（`PASSWORD` 为 CookieCloud 配置密码）；
  过期过滤、黑名单、Cloudflare-only 组过滤与域名归组；`CookieCloudSync` 自定义
  `Debug` 不输出 Cookie 值。
- 新增 [site_indexer.rs](../crates/omni-clients/src/site_indexer.rs)：
  `SiteIndexer` 统一路由与三种纯 Rust 解析器：
  - NexusPHP/HTML（`scraper` DOM 解析 + html5ever 有界 TreeSink 预扫描，支持
    `site.note.selectors` CSS 覆盖；默认只选择
    顶层 `table.torrents` 行，避免嵌套 `table.torrentname` 行重复）；
  - RSS 2.0 / Atom / Torznab（`quick-xml` 事件流，不构建完整 DOM，支持
    `torznab:attr` 的 seeders/peers/size/volume factors/imdb/grabs/magneturl）；
  - JSON API（Unit3D `data[].attributes`、Gazelle 风格与 `site.note.mapping`
    自定义路径）。
  所有解析器单页硬上限 `MAX_TORRENTS_PER_SITE_PAGE = 500`，字段长度裁剪，
  非法输入返回错误不 panic；`test_site` 检测登录重定向/登录页特征并记录
  `SiteStatistic`。

### 3. `omni-engine`

- 新增 `src/search/`：
  - [types.rs](../crates/omni-engine/src/search/types.rs)：`TorrentInfo`（v3 字段，
    不含 `site_cookie`/`site_ua`）、`SearchContext`、`ScoreBreakdown`、
    `SearchSourcePage`、`SearchDiagnostics`、`SearchStreamEvent` 等。
    `SearchContext` 的大字段（`meta_info`/`media_info`/`torrent_info`/
    `score_breakdown`）使用 `Box`，结构体内联大小由 **1864 B 降至 144 B**。
  - [scorer.rs](../crates/omni-engine/src/search/scorer.rs)：确定性评分
    （分辨率、片源、HDR、语言/字幕、促销、做种健康度、站点优先级、H&R 惩罚），
    输出可解释 `ScoreBreakdown` 明细与固定顺序 reasons。
  - [dedup.rs](../crates/omni-engine/src/search/dedup.rs)：按 infohash、规范化
    enclosure URL、`(domain, normalized_title, size)` 三级键去重，保留高分条目。
  - [cache.rs](../crates/omni-engine/src/search/cache.rs)：两个缓存均改为内部
    `Mutex` 有界结构（`HashMap` + `VecDeque` 代际 O(1) 淘汰 + 精确字节计数 +
    TTL 清理），并发写入下条目数与字节权重都不会越界。`SearchResultCache`
    总权重 4 MiB、单条 256 KiB、硬条目上限 64、TTL 15 分钟、按 `user_id`
    隔离，保守估算结构体/`Vec`/嵌套 String/JSON 堆开销 ×2 且单条最低 1024 B；
    结果超过 256 条时在克隆/序列化前直接跳过并失效旧条目。`TorrentCache`
    4 MiB、硬条目上限 2000、TTL 1 小时，键为
    `(domain, SHA-256(len(title):title|len(description):description|len(enclosure):enclosure))`
    的小写十六进制（路线 A：独立现代 API，不再兼容 MoviePilot v3 的 MD5 拼接
    怪癖；长度前缀消除字段拼接碰撞）；真实条目采用载荷字节 + 131072 B 保守
    常驻开销计重（基准中稳定约 31 条），小条目仍可达到 2000 条硬上限；更新
    已存在 key 绝不淘汰无关条目，超预算则拒绝并保留旧值。
  - [engine.rs](../crates/omni-engine/src/search/engine.rs)：`SearchEngine` 使用
    `FuturesUnordered` 并发扇出（单次搜索 `Semaphore(8)`、站点超时
    `clamp(3, 60)s`），无生产代码 `tokio::spawn`；慢站/超时/熔断/限流/HTTP 500/
    解析失败只影响该站诊断并记录统计，快站结果立即以 `SiteResults` 事件产出；
    丢弃 `SearchStream` 即取消全部在途站点 future。支持 `site.filter` 安全正则
    编译（1 MiB `size_limit`/`dfa_size_limit`，非法/超限告警跳过）、
    `search_title`/`search_media`/`browse_site`/`test_site`/`reidentify_torrent`。
  - 精确媒体搜索使用 `MediaScraper::detail` 获取目标，生成标题/原名/季号关键词，
    按媒体类型、标题标准化/相似度、年份（电影 ±1 年）、季数、IMDb ID 判定
    `media_info_is_target`/`match_status`/`match_reason`，并记录拒绝原因诊断。

### 4. `omni-server`

- `AppState` 增加 `sites`、`site_stats`、`http`、`search`、`sse_semaphore(16)`、
  `sse_absolute_timeout_ms`（默认 120000，供测试注入固定墙钟超时）；
  站点搜索与 `MediaScraper` 复用同一 `HttpClient`（同一连接池/TLS 配置）。
- 新增 [api/site.rs](../crates/omni-server/src/api/site.rs)、
  [api/search.rs](../crates/omni-server/src/api/search.rs)、
  [api/torrent.rs](../crates/omni-server/src/api/torrent.rs)，路由挂载于 `/api/v1`：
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
  脱敏 `SiteRecord`（`url`/`note` 中敏感 query 亦脱敏）；`PUT /site/` 仅超管可用，
  非超管一律 403；超管缺失或 `[REDACTED]` 凭据保持原值，显式 `null`/空串清空；
  `/site/domain` 与 `/site/statistic*` 仅超管，非超管浏览停用站点返回 403。
  `site.note` 静态加密存储，`url` 存储层拒绝 `?`/`#`（见凭据章节）。SSE 使用
  默认 `data: {"type":...}` 消息帧，仅接受 `ResourceAuth` Cookie，返回 200 前
  完成媒体/站点初始化；每个响应由独立驱动任务持有 `SearchStream`、permit 与
  容量 8 的有界 mpsc（7 个非终止槽位 + 1 个保留终止槽位），固定墙钟 deadline
  默认 120 秒（引擎总预算 90 秒），到期或客户端断开立即释放 permit 并取消上游，
  慢消费者不会阻塞 deadline 且不会丢失 `stream_timeout`/`stream_failed` 终态；
  `done`/`error` 后立即退出；满载返回 429 + `Retry-After`；所有校验错误返回
  422 `ValidationIssue[]`。

## 五大内存与防泄漏红线证明

| 红线 | 代码落点 | 测试/实测证据 |
|---|---|---|
| 零无界集合 | `SiteControlRegistry` moka 512 + 65min TTI；限流窗口 1024；统计 ring 20；搜索缓存 4MiB/单条 256KiB/64 条/15min；种子缓存 4MiB/2000 条/1h（真实条目保守计权）；解析单页 500 条 | storage ring 100 次仅 20 条；clients 限流窗口与 registry 驱逐；engine 缓存容量/字节/TTL/硬上限测试；parsers 501 条截断测试 |
| 有界并发 | 站点信号量(4) → 全局 `ProviderKind::Site`(8) 顺序；单次搜索 `Semaphore(8)`；全局 SSE `Semaphore(16)` | clients 并发峰值≤4 测试；server SSE 16 permit 饱和返回 429 测试 |
| 流式优先与硬上限 | reqwest `bytes_stream` 4 MiB；quick-xml 事件流；解析器 500 条 + 字段裁剪；`SearchContext` Box 化；缓存紧凑 JSON 载荷 | `MAX_RESPONSE_BYTES` 超限测试；XML/HTML/JSON 500 条上限测试；`SearchContext` 144 B |
| 生命周期受控 | SSE 使用单个受控驱动任务（固定 deadline + 容量 8 有界 channel，7+1 保留终止槽位），任务持有 `SearchStream`/permit 并在 deadline、断开或终态时退出；引擎用 `FuturesUnordered`；无持锁 `.await` | engine drop 取消慢站 TCP EOF 测试；server 断开后慢站 active 归零 + permit 恢复；慢消费者不读响应体时 deadline 仍释放 permit 并取消上游，channel 填满时仍收到 `stream_timeout` 测试 |
| 稳态 RSS | `scripts/phase3_rss.py` 对 release 二进制执行 6 轮多站并发搜索 + SSE + 种子缓存淘汰 + 站点 CRUD | 见下表：多轮复跑最坏稳态峰值 25,184 KB（24.59 MB）、运行期/恶意轮末 25,504 KB（24.91 MB），round1→round6 增长 448–1,264 KB |

### 6 轮稳态 RSS 实测（macOS arm64 release，`mimalloc`，thin LTO，`panic=abort`）

命令：`cargo build --release --bin omnipilot && python3 scripts/phase3_rss.py`

最新复测（后台 15 ms 高频采样线程；含 1 轮恶意嵌套 HTML + 500 行负载）：

| 轮次 | 轮末 RSS (KB) | RSS (MB) | 种子缓存条目 |
|---|---:|---:|---:|
| 1 | 23,648 | 23.09 | 31 |
| 2 | 24,192 | 23.62 | 31 |
| 3 | 24,192 | 23.62 | 31 |
| 4 | 24,192 | 23.62 | 31 |
| 5 | 24,208 | 23.64 | 31 |
| 6 | 24,224 | 23.66 | 31 |

- 最新复跑稳态峰值：**24,224 KB ≈ 23.66 MB**（门禁 ≤ 25 MB = 25,600 KB）。
- 最新复跑运行期高频采样峰值：**24,512 KB ≈ 23.94 MB**（31 个样本，15 ms 间隔）。
- 恶意轮（2000 层嵌套 `<div class="promo">` + 500 行 HTML，`/site/resource`
  浏览解析）：轮末 **24,512 KB ≈ 23.94 MB**，500 条结果全部返回且 HTML 站点命中。
- 最新 round1→round6 增长：**576 KB**（门禁 < 2 MB）。
- 第二轮复跑（同一 release 二进制，启用 `site.note` AEAD）：轮末
  23,296/23,312/23,680/24,096/24,160/24,160 KB；稳态峰值 **24,160 KB
  （23.59 MB）**、运行期峰值 **24,464 KB（23.89 MB）**、恶意轮末 **24,480 KB
  （23.91 MB）**、round1→round6 增长 **864 KB**，PASS。
- 第三轮复跑（C1/SSE 复查修复后的 release 二进制）：轮末
  23,504/23,584/23,616/23,648/23,856/24,192 KB；稳态峰值 **24,192 KB
  （23.62 MB）**、运行期峰值 **24,192 KB（23.62 MB）**、恶意轮末 **24,656 KB
  （24.08 MB）**、增长 **688 KB**，PASS。
- 手写预扫描时期三轮最坏值：稳态峰值 24,560 KB、运行期/恶意轮末峰值
  24,976 KB（24.39 MB），增长区间 512–864 KB。
- 有界 html5ever sink 落地后的四轮复跑（含 linked-list arena 与 template 深度
  修复）：稳态峰值区间 24,224–25,184 KB、运行期/恶意轮末区间
  24,512–25,504 KB；最坏值 **25,504 KB ≈ 24.91 MB**（距 25,600 KB 门禁余量
  96 KB），增长区间 448–1,264 KB，全部 PASS；内存余量较紧已列为残余风险。
- 基准已启用 `AppConfig::ensure_secrets` 生成的 `.vault_key` 与全库凭据
  XChaCha20-Poly1305 加解密（含 `site.note`），站点 CRUD/搜索/缓存路径均走加密仓储。
- 每轮普通负载：12 个并发多站聚合搜索（3 个协议站点 × 60 条，断言 3 站点全部
  命中）、3 个并发 SSE 流（默认 `data:` 帧，`start → site/result ×3 → done`，
  覆盖 3 站点）、种子缓存非空 + 删除后按单站重新搜索重填校验、站点 CRUD。
- 恶意轮单路顺序执行并走 `/site/resource`（只返回 `TorrentInfo`），避免把
  并发客户端/评分上下文的测试夹具内存误计入解析器成本；正常 6 轮仍为 12 并发。

## 安全与凭据隔离证明

- `SiteRecord`/`NewSite`/`SitePatch`、`SiteHttpRequest`、`SiteHttpResponse`、
  `CookieCloudConfig`、`CookieCloudSync` 均自定义 `Debug` 脱敏；错误消息使用
  `without_url()` + `ClientError::redact_secrets` 精确替换原始/URL 编码凭据。
- 测试覆盖：`SiteRecord`/`NewSite`/`SitePatch` Debug 与 Serialize 不含
  cookie/apikey/token/rss；`SiteHttpRequest`/`SiteHttpResponse` Debug 不含
  URL 查询串/响应体凭据；`CookieCloudSync` Debug 不含 Cookie 值；
  CookieCloud 错密/畸形密文拒绝且错误不含密钥；跨源重定向目标服务器请求计数为 0，
  Cookie/Authorization 未泄漏。
- 非超管站点列表仅 `SiteOption`；`PUT /site/` 仅 Superuser，非超管一律 403；
  超管缺失/空/`[REDACTED]` 凭据保留、显式 `null`/空串清空；`GET /site/domain`
  返回脱敏投影。`site.note` 静态加密，`url` 存储层拒绝 `?`/`#`。
- CookieCloud 兼容向量由 OpenSSL 4.1.0 生成并回验（`Salted__` + MD5
  AES-256-CBC + PKCS7 严格去填充；`md5("{uuid}-{PASSWORD}")[..16]` 密钥派生（`PASSWORD` 为 CookieCloud 配置密码）；
  错密拒绝、畸形密文防 panic、域名归组/黑名单/Cloudflare 过滤测试；www/裸域
  归组与常见二级公共后缀（`www.example.co.uk` → `example.co.uk`）有专项回归。

## 慢站隔离与 SSE 取消实测

- **引擎首包延迟**：`omni-engine/tests/search.rs::stream_yields_fast_site_results_before_slow_site_finishes`
  使用 50 ms 快站与 1.8 s 慢站；断言快站 `SiteResults` 在 **< 700 ms** 到达，
  慢站事件 **≥ 1500 ms** 才完成，且最终两个站点结果都在 `Done` 中。测试通过。
- **SSE 渐进事件**：`omni-server/tests/site_search_api.rs::sse_stream_auth_events_isolation_cancel_and_cap`
  验证仅资源 Cookie 可访问（Bearer-only 401）、事件顺序
  `start → site → result → done`、快站结果先于慢站（慢站 timeout=3s）。
- **客户端提前断开**：同一测试在只收到 `start` 后丢弃 SSE 响应体，慢站 mock
  的 active 计数在 5 s 断言窗口内归零（请求 future 被 Drop 取消），随后
  16 个 SSE permit 全部恢复；另由 engine 的 drop 测试验证慢站 TCP 连接在
  2 s 内看到 EOF。测试通过。
- **SSE 并发上限**：同一测试直接占满 16 个 permit，下一路 SSE 请求返回 429，
  并带 `Retry-After`。
- **慢消费者固定墙钟超时**：`sse_slow_consumer_deadline_releases_permit_and_cancels_upstream`
  注入 `sse_absolute_timeout_ms=800`，读取首个 SSE chunk 后保持响应体存活但不再
  读取；断言慢站 `slow_active` 在 deadline 后归零、16 个 permit 全部恢复，并在
  排空响应体时看到补发的 `stream_timeout` 事件。驱动任务使用容量 8 的有界
  mpsc，发送与 `next_event()` 均同时监听固定 deadline 和 `tx.closed()`。

## 凭据静态加密与种子哈希升级（路线 A）

### 1. 独立主密钥与 `AppConfig`

- 新增 `AppConfig::vault_key`（`OMNIPILOT_VAULT_KEY`，`Debug` 输出
  `vault_key: "[REDACTED]"`）；未显式配置时由 `AppConfig::ensure_secrets`
  使用 32 字节 CSPRNG 生成，复用现有原子密钥文件流程持久化到
  `{data_dir}/.vault_key`（Unix `0600`，临时文件 + 同目录硬链接发布，拒绝
  符号链接/非普通文件），重启后保持同一密钥。
- 显式值要求至少 32 字节（`OMNIPILOT_VAULT_KEY must be at least 32 bytes`），
  且必须与显式 `OMNIPILOT_SECRET_KEY` / `OMNIPILOT_RESOURCE_SECRET_KEY` 不同；
  `ensure_secrets` 在全部显式/持久化密钥解析完成后统一两两不等校验（覆盖
  explicit-vs-explicit、explicit-vs-persisted、persisted-vs-persisted），持久化
  重复密钥返回配置错误。密钥文件发布（同目录硬链接 + 删除临时文件）后，Unix
  平台对父目录执行 `File::open(parent)?.sync_all()` 持久化目录项。
  显式值不写入文件，且与 JWT `secret_key` / 资源 Cookie `resource_secret_key`
  使用完全独立的配置项与文件。轮换 JWT 密钥不会改变 vault 主密钥。
- 生成的密钥字符串采用现有密钥文件的 base64url(32 字节随机值) 表示，再经
  HKDF-SHA256 扩展为固定 32 字节 AEAD 密钥；密钥域通过 HKDF 固定 salt/info
  与 JWT/资源签名完全隔离。

### 2. `omni-storage::vault::CredentialVault`

- 公共原语：`pub mod vault` + `pub use CredentialVault`，Phase 4/5/6 可直接复用；
  提供 `from_master_key` / `new` / `generate`、`encrypt` / `decrypt` 以及
  `encrypt_field` / `decrypt_field`（表、列、`row_id` 绑定）。
- 算法：纯 Rust `XChaCha20-Poly1305`（192-bit/24 字节 CSPRNG 随机 Nonce），
  HKDF-SHA256 派生 32 字节密钥；密钥以 `zeroize::Zeroizing<[u8; 32]>` 持有，
  Drop 时清零，不缓存明文/密文（0 额外无界状态）；自定义 `Debug` 仅输出
  `[REDACTED]`。
- 密文格式：`enc:v1:<base64url_nopad(nonce || ciphertext_with_tag)>`（版本化
  前缀，便于未来平滑轮换算法/密钥）。
- AAD：`omnipilot:v1:{table}:{column}:{row_id}`。`SiteRepo` 固定表 `site`，
  列 `rss`/`cookie`/`apikey`/`token`/`note`，`row_id` 为自增主键；跨表/跨列/跨行
  替换密文都会导致认证失败。`note` 使用同一 AEAD 原语加密其序列化 JSON 明文
  （AAD 为 `omnipilot:v1:site:note:{row_id}`）。
- 写入语义：`create` 先以 NULL 凭据（含 `note`）插入行取得自增 `id`，在同一
  `BEGIN IMMEDIATE` 事务内按 `row_id` 加密五个字段并回写，再读取解密结果；
  明文从不写入 SQLite/WAL。`update` 按 `id` 加密变更值，`note` 的
  `Some(Some(json))` 加密写入、`Some(None)` 清空、`None` 保留；`set_cookie` 与
  `sync_cookies_by_domain`（www/裸域双向匹配、精确域名优先、父域回退）同样按
  每行 `row_id` 加密。
- 读取语义：`SiteRepo` 全链路透明解密；非 NULL 凭据（含 `note`）必须带
  `enc:v1:` 前缀，篡改、错密钥、跨行/跨列挪用、明文注入均返回
  `StorageError::Encryption`（fail-closed），绝不把未解密内容当明文返回。
  旧库明文行（包括旧库明文 `note`）不做静默回退（fail-closed）；本轮未提供
  自动明文迁移，升级前需先用原生 SQL 导出旧值，再通过 `NewSite`/`SiteRepo::create`
  重建或直接加密 UPDATE，并对旧明文做安全删除/VACUUM。
  `url` 仍为明文配置字段（输出已脱敏），但 `SiteRepo::create`/`update` 在事务前
  拒绝含 `?` 或 `#` 的 `url`（`StorageError::InvalidData`），避免 query/fragment
  凭据落库；`note.search_path` 等 JSON 内容已整体静态加密。

### 3. 路线 A：TorrentCache 哈希

- `TorrentCache` 键哈希从 `MD5(title + description)` 升级为
  `SHA-256(len(title):title | len(description):description | len(enclosure):enclosure)`
  的小写十六进制（长度按 UTF-8 字节十进制计数，字段以 `|` 分隔），复用
  workspace `sha2`；`omni-engine` 移除 `md-5` 直接依赖，`omni-clients` 的
  CookieCloud 协议 MD5 保留。
- 新测试证明 `("ab","c","d")` 与 `("a","bc","d")` 哈希不同、64 位小写
  hex、仅 enclosure 不同也会改变哈希；缓存更新已有 key 仍不淘汰无关条目。

### 4. 新增直接依赖

- `omni-storage`：`chacha20poly1305 0.11`（启用 `zeroize` feature）、
  `hkdf 0.12`、`zeroize 1`（均已在 workspace 管理），并直接声明
  `base64 0.22` / `sha2 0.10`。
- `omni-engine`：新增 `sha2.workspace`，移除 `md-5` 直接依赖；
  `Cargo.lock` 仍保留 `omni-clients` 使用的 `md-5`。

## 验收门禁

| 门禁 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 零差异 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 零警告 |
| `cargo test --workspace` | **485 passed, 0 failed**（37 个测试二进制/文档测试套件） |
| `python3 -m py_compile scripts/phase3_rss.py` | 通过；`uvx ruff check`、`uvx black --check`、`uvx mypy` 全部通过 |
| `python3 scripts/phase3_rss.py`（release，开启全库凭据加密含 `site.note`） | 多轮复跑最坏：稳态峰值 25,184 KB、运行期/恶意轮末 25,504 KB，增长 448–1,264 KB，PASS（余量 96 KB） |
| 提交者 | `tuoro`（基线 `c02d315`；第一轮红队 `d6f35c2`；第二轮前置升级 `b03d06c`；第二轮修复提交见最终交付回复；本文件不写邮箱） |
| 个人路径/邮箱残留 | `git grep` 检查无个人本地路径与个人邮箱；仓库文件未写入本地路径 |

测试分布（全仓，含 Phase 0/1/2 既有测试）：`omni-core 32`、`omni-meta 44`（黄金
识别测试 100% 通过）、`omni-storage 62`、`omni-clients 200`、`omni-engine 77`、
`omni-server 70`、其余 0；合计 **485**。

Phase 3 新增重点测试：
- `omni-clients/tests/site_parsers.rs` 44 项：NexusPHP/Torznab/Atom/Unit3D/Gazelle/
  自定义 JSON 映射、体积单位、促销/H&R/IMDb、危险链接拒绝、magnet、CSS 覆盖、
  三类解析器 500 条上限、畸形输入、端到端 mock 站点与统计记录；第二轮补充
  `prescan_html` 非 void 自闭合/错配闭合标签、注释/CDATA/属性名引号/`=` 属性
  状态/HTML5 作用域与格式化元素重建绕过深度拒绝、JSON 截断尾部深度/对象 key
  上限、登录重定向静态消息与路径 query 值脱敏回归。
- `omni-clients/tests/site_http.rs` 18 项：站点请求头/响应元数据、5xx 脱敏与熔断、
  4xx 健康、限流不触发熔断、超时、4 MiB 上限、熔断隔离、真实限流间隔、
  单站并发≤4、严格 same-origin 重定向、同 host 不同端口 302 阻断（第二端口
  0 请求）、`site_get_with` 解析期间持有许可、256 边界截断脱敏、registry 驱逐、
  Debug 脱敏。
- `omni-clients/tests/cookiecloud.rs` 15 项：OpenSSL 固定向量、往返、错密、畸形
  base64/前缀/长度/填充、过期/黑名单/Cloudflare 过滤、Debug 脱敏、远端 fetch；
  www/裸域归组与常见二级公共后缀（不产生 `co.uk`/`com.au` 归组键）回归。
- `omni-storage` 62 项（含 5 项 `vault` 单元 + 2 项加密集成）：XChaCha20-Poly1305
  版本前缀/随机 Nonce、篡改/错密钥/跨行/跨列/明文注入 fail-closed、Debug 脱敏、
  短主密钥拒绝、空明文往返；`SiteRepo` 创建/更新/`set_cookie`/CookieCloud
  同步全部落盘 `enc:v1:`（含 `note`），原生 SQL 与 SQLite 主/WAL/SHM 文件扫描
  零明文子串，`url` 含 `?`/`#` 的 create/update 拒绝且旧值不变，www/裸域双向
  同步与精确优先、`list_active_limited` SQL 限流均有专项测试；PUT 保留/显式
  清空语义与仅 Superuser 由 server 测试覆盖。
- `omni-core` 32 项：`vault_key` 默认/环境变量/显式值保留、32 字节最小长度、
  `.vault_key` 与 `.secret_key`/`.resource_secret_key` 互异（含三组持久化重复
  密钥两两拒绝）、持久化权限 0600、重启复用、显式值不落盘、短文件/符号链接
  拒绝、已有文件权限收紧到 0600、JWT 轮换不影响 vault key、Debug 四处
  `[REDACTED]`；密钥文件发布后 Unix 父目录 fsync。
- `omni-engine/tests/search.rs` 23 项 + 54 项单元：慢站不阻塞快站首包、超时/500/
  非法 XML 隔离、drop 取消、评分确定性、去重、媒体标题/年份/季/IMDb 匹配、
  分页、缓存 TTL/字节/硬上限、brief 截断不改哈希、站点过滤非法正则告警、
  重新识别、长度前缀 SHA-256 哈希防碰撞（`("ab","c","d")` vs `("a","bc","d")`）；
  `HDRip` 不误计 HDR、无 `site_ids` 时 SQL LIMIT 65 站点加载（恰 64 个不误告警）、
  指定 `site_ids` 时逐 id 读取并保持去重/排序/截断语义。
- `omni-server/tests/site_search_api.rs` 9 项：站点 CRUD/422 矩阵、非超管投影、
  `PUT /site/` 非超管全 403 与超管凭据保留/清空、域名归一化、优先级、Cookie
  设置、统计、连通性测试、资源浏览、CookieCloud 同步与缺配置、标题/媒体搜索、
  last/context、SSE 认证/事件/隔离/断开取消/429、慢消费者固定墙钟 deadline
  释放 permit 并取消上游、channel 填满时保留槽位仍送达 `stream_timeout`、
  种子缓存 CRUD 与重识别。

## 配置面与夹具差异（不把 green 扩大为生产语义证明）

| 轴 | 测试/基准夹具 | 生产默认 / 未覆盖 |
|---|---|---|
| 平台/构建 | macOS arm64 release，mimalloc，thin LTO，panic=abort | 其他架构/分配器/系统页缓存下的 RSS 与行为未知 |
| SQLite | sqlx 0.8.6 bundled SQLite；临时文件库；并发测试 1–2 连接 | 生产 `Database::init(url, 2)`；外部系统 SQLite 版本未验证 |
| 站点协议 | 本地 HTTP mock（HTML/RSS/JSON），部分测试显式 `search_path` | 真实私站 HTTPS、Cloudflare、登录态、分页差异未覆盖；默认 URL 嗅探由 parser 单测覆盖 |
| HTTP/限流 | 本地 loopback；16 全局/8 单源/4 单站；窗口上限 1024 | 真实网络 MTU/代理/TLS 证书、真实时钟漂移、长时窗口未验证 |
| CookieCloud | 本地 mock + OpenSSL 固定向量；固定 30s 超时；www/裸域与二级公共后缀归组测试 | 真实 CookieCloud 服务、HTTPS 证书、完整公共后缀列表与大规模 Cookie 数据未验证 |
| 凭据静态加密 | XChaCha20-Poly1305（24 B 随机 Nonce）+ HKDF-SHA256；`enc:v1:` 密文；AAD 绑定 `omnipilot:v1:site:{column}:{row_id}`；`.vault_key` 0600 独立持久化；`site.note` 同法加密，`url` 存储层拒绝 `?`/`#` | 旧库明文行（含旧 `note`）fail-closed（无静默回退）；密钥轮换流程未提供 |
| 种子哈希 | 长度前缀 SHA-256（title/description/enclosure），64 位小写 hex；omni-engine 无直接 md-5 | 历史 MD5 缓存键不兼容（路线 A 预期行为） |
| 搜索缓存 | 默认 4 MiB/256 KiB/64 条/15min 与 4 MiB/2000 条/1h；真实条目 131072 B 保守开销（基准约 31 条）；小条目仍达 2000 条硬上限 | 多用户长时 TTL 淘汰、真实条目满载 2000 条的实际内存未覆盖 |
| 搜索并发 | 单次 `Semaphore(8)`、站点超时 clamp 3–60s；基准 12 并发搜索 + 3 SSE | 真实高延迟站点组合、跨站队头阻塞的长稳压测未覆盖 |
| SSE | 15s KeepAlive；16 permit；固定墙钟 deadline 120s（可注入测试）、引擎总预算 90s；独立驱动任务 + 容量 8 有界 mpsc（7 非终止 + 1 保留终止槽位），慢消费者/断开均释放 permit 并取消上游且不丢终态事件 | 17 路真实并发连接、反向代理缓冲、HTTP/2 断开语义未验证 |
| 媒体搜索 | 本地 mock TMDB；`DOUBAN_ENABLED=false` | 真实 TMDB/豆瓣 HTTPS 与配额限制未验证 |
| Python 脚本 | `py_compile` + `uvx ruff`/`black`/`mypy`；本地 mock 站点与临时 data dir | 仅作基准驱动，不进入生产运行时；真实网络/私站/外部 CookieCloud 未验证 |

## 红队对抗修复记录（基线 `c02d315` 之后）

### Critical

| 编号 | 修复 | 回归证据 |
|---|---|---|
| C1 | HTML 默认行改为标签边界切片 + 逐行小 DOM；预扫描限制节点 ≤100000、深度 ≤4096；promo 只读直接文本/属性并在 256 B 停止；`element_text` 2048 B 提前停；500 条检查提前到 `parse_html_row` 之前；`site_get_with` 在许可持有期间解析；`browse_site*` 加站点超时 | 2000 层嵌套 promo 毫秒级解析、5000 层/100001 节点拒绝、501 行不再解析第 501 行、`site_get_with` 许可断言、browse 超时测试 |
| C2 | `site_secrets` 登记 rss/search_path/url/最终渲染 URL 的全部非空 query 值与路径密钥段；脱敏 key 补 `passkey`/密码/`secret`/`authkey`；`truncate_for_message` 先精确脱敏完整原文→通用脱敏→截断；引擎错误仅输出 `http_403`/`http_500`/`timeout`/`rate_limited`/`circuit_open`/`parse_error` 等安全码，SSE/诊断不含上游响应体 | clients 403 响应体 256 边界脱敏测试；engine `sse_error_summary_never_leaks_upstream_403_body_or_query_secrets` 零残留测试 |
| C3 | `same_origin_or_standard_upgrade` 统一 host 大小写不敏感 + `port_or_known_default()` 相等，仅允许 http:80→https:443；http redirect policy、`resolve_site_url`、`build_page_url` 共用；跨 origin 重定向在跟随前拒绝，第二端口 0 请求 | `site_http` 同 host 不同端口 302 拒绝 + 第二端口 0 请求；标准端口升级/降级矩阵；`site_parsers` 跨端口模板 0 网络 |

### Major

| 编号 | 修复 |
|---|---|
| M1 | SSE 先校验参数、解析目标媒体与站点列表（失败返回 4xx/5xx JSON）；流内初始化/意外结束补终态 `error` 事件，绝不静默 200 EOF；非法媒体 ID 返回 422 |
| M2 | 共享 `paginate` helper：page/count 均省略返回全量；任一提供时 1-based 分页并写准确 `X-Total-Count`/`X-Result-Count`/`X-Page`/`X-Page-Size`；覆盖 site/rss/statistic/last/torrent-cache/media；`SearchResultCache` 存切片前完整结果；站点抓取页 `site_page` 与集合分页分离 |
| M3 | SSE 默认 `data: {"type":"start"|"site"|"result"|"done"|"error"}` 帧，直接 typed 序列化；`themoviedb`/`tmdb`/`douban` 别名归一；`mtype` 严格枚举 422；补齐 `manual_paging`/`source`/`include_candidates`/`music_type` 校验与透传 |
| M4 | `/site/domain`、`/site/statistic*` 收紧为 `Superuser`；`url`/`note` 敏感 query 脱敏；非超管浏览停用站点返回 403 |
| M5 | 凭据双层 Option：缺失/`[REDACTED]` 保留，超管显式 `null`/空串清空；非超管 PUT 保留凭据且禁止改 origin；cookie set 仍仅超管（非超管 403）；Debug/API 脱敏不变 |
| M6 | 迁移 `ux_site_domain(domain)` 唯一索引；create/update 事务内冲突检测并映射 `SiteDomainConflict` → API 409 |
| M7 | CookieCloud 域名折叠（≤3 段取后两段）、精确/`.entry` 后缀黑名单（禁 `contains`）、黑名单仅计数不移除 Cookie（已有站点可刷新）、毫秒过期折算；存储侧 sync 先精确后父域回退 |
| M8 | 仅电影 ±1 年；电视剧用指定季 `air_date` 年份，无季信息跳过首播年过滤；Breaking Bad S05 回归 |
| M9 | `matched` 仅完全相等或 IMDb 精确；Contains 整词边界/Similar 高相似度（Dice≥0.8）降级 `candidate`；It/Up/Her 反例 |
| M10 | 媒体目标去重多关键词（本地化/英文/原名，TV 加 Sxx，最多 3 次请求）；按 `site.note.language` 排序，空结果/普通 4xx 回退下一关键词；中英文站点测试 |
| M11 | 显式 reidentify 调 `detail(..., None)` 不传标题推导 type_hint；`update_identity` 覆盖/清空 poster/backdrop/music_type |
| M12 | 种子缓存哈希当时改 v3 兼容 `MD5(title + description)`；本轮路线 A 已升级为长度前缀 SHA-256（含 enclosure），DELETE 不存在返回 404 |
| M13 | `SearchResultCache` 改有界 Mutex 结构：64 条硬上限、4 MiB、保守 ×2 权重（最低 1024 B）；写入前估算，超大跳过并失效旧条目；10,000 次写入压力测试 |
| M14 | `TorrentCache` 改 `Mutex<Inner>`：HashMap + VecDeque 代际 O(1) 淘汰、精确字节计数、TTL 清理；并发绝对 ≤2000 条/≤4 MiB；更新已有 key 不淘汰无关条目；16 线程×500 压测 |
| M15 | XML 深度≤64、captures≤64、属性≤64、增量 `text_len`、满 500 即停；JSON 流式 Visitor 早停 500 项并跳过剩余元素，深度/对象 key 受限，禁止全量 `Value` 树 |
| M16 | 引擎总 deadline 90 秒（到点丢弃流/队列并产出 `search_timeout` Error）；SSE 绝对上限 120 秒；懒调度队列最多 8 个 boxed future，完成一个再推下一个 |
| M17 | 单次搜索站点硬限 64、结果硬限 2000（带 warning）；`SearchContext.media_info` 用 `Arc<MediaInfo>` 零拷贝；SSE 直接 typed 序列化 |
| M18 | Dolby Vision 只认 `resource_effect`/完整词边界，不对 `restype` 做 `.contains("dv")`；DVDRip/HDDVD 反例测试 |
| M19 | SSE 断连测试慢站 timeout=15s（>5s 断言窗口）；RSS 脚本后台 15ms 采样真实运行期峰值、断言 3 站点命中/SSE 类型与覆盖/缓存非空且删除重填、追加恶意嵌套 HTML+500 行轮次；稳态/运行期/恶意轮末均 ≤25MB |

### Minor

- 促销评分只读结构化 `volume_factor`/上下传因子，`Free Guy` 不误判。
- 去重回退键在无 enclosure 且 size=0 时纳入规范化 `page_url`/`description`。
- `SiteControlRegistry` TTI 调至 65 分钟。
- `site.filter` 正则有界缓存（128 条，成功/失败均缓存）。
- `CircuitOpen`/`RateLimited` 不计站点失败统计；`record_outcome` 移出 HTTP 超时包装；`test_site` 同样跳过这两类失败。
- `/search/last/context` 无历史返回空 `SearchLastContext::empty()` 对象。
- `TorrentInfo` 自定义 Debug 脱敏 `enclosure`/`page_url` 查询参数。
- 文档移除邮箱字面量并更新上述复测数据；Python 检查使用 `uvx ruff`/`black`/`mypy` 全部通过。

### 第二轮红队对抗修复（基线 `b03d06c` 之后）

| 类别/编号 | 问题 | 修复 | 回归证据 |
|---|---|---|---|
| Critical C1 | `prescan_html` 未区分 HTML5 void 元素，非 void `<div/>` 与错配 `</x>` 可绕过深度上限；后续复查又发现注释/CDATA/属性名引号/`=` 属性状态/HTML5 作用域/adoption agency 等手写近似绕过。 | 删除手写预扫描，改用 **html5ever 0.27 有界 TreeSink**：与 `scraper` 相同的完整 HTML5 tokenizer/树构建语义（void、raw text、注释/CDATA、作用域、adoption agency、form/td 插入模式、隐式元素与重挂载均按规范处理）；轻量 arena 只保存元素名、父子链、深度与按需子树高度，不保存属性/文本/DOM 内容，节点改为 first_child/next_sibling 链避免每节点 Vec 分配；append/append_before_sibling/reparent_children 实时检查深度（>4096）与创建节点数（>100000，另留 3 个隐式 html/head/body 余量），超限返回 `InvalidResponse`；模板内容 fragment 也作为 template 子节点挂接以继承深度；`html5ever` 已是 `scraper` 传递依赖，新增直接依赖不新增锁定版本。 | `nexusphp_prescan_rejects_self_closing_non_void_and_mismatched_closers` 与 `nexusphp_prescan_rejects_comment_cdata_quote_and_scope_bypasses` 覆盖 `<div/>`、`<div></x>`、`<!--x--!>`/`<!-->`/`<!--->`/`<![CDATA[>`/`<div ">`/`<div ="foo>`/`<div = "foo>`/`<div a/="x>`/`<div a="x" ="y>`/`<div a=b ="y>`/`</div ="x>`/`<div" = "foo>`/`</div" = "foo>`/`<div="foo>` 后续 5000 层、td 作用域内重复 `</div>` 均拒绝；正常表格闭合仍解析 2 条；额外探针验证 `<b><i></b>`/`<a><b></a>`/`<form><div></form>`/`<td><span></td>` 等深 DOM 拒绝、浅 DOM 模式接受；`<div>`×3000 + `<template>` + `<div>`×2000 模板内容深度回归拒绝；2000 层正常页面与 100001 节点测试通过 |
| Major M20 | `PUT /api/v1/site/` 允许非超管保留/写入/改 origin | 收紧为 `Superuser` extractor，非超管一律 403；移除 `existing`/`can_clear` 非超管分支；凭据缺失/`[REDACTED]` 保留、显式 `null`/空串清空仅超管可用 | server `site_crud_projection_and_validation` 对非超管全部 payload 断言 403 且站点快照不变；超管 PUT 覆盖保留/清空/更新 |
| Major M21 | 持久化密钥重复未校验；密钥文件发布后父目录未 fsync | `ensure_secrets` 解析完全部显式/持久化密钥后统一两两不等校验（含 persisted-vs-persisted）；Unix 下 hard_link/remove_file 后 `File::open(parent)?.sync_all()` | core `persisted_duplicate_secrets_are_rejected` 覆盖三组重复持久化密钥；既有显式/长度/权限测试保持通过 |
| Major M22 | `site.note` 明文落盘；`site.url` 可携带 query/fragment 凭据 | `note` 全链路 AEAD 加密（AAD 列名 `note`）：create 先 NULL 插入再加密回写、update 加密/清空/保留、读取透明解密且旧明文 fail-closed；`SiteRepo` create/update 事务前拒绝含 `?`/`#` 的 `url`（`InvalidData`） | storage 加密集成测试原生 SQL 断言 `note` 为 `enc:v1:` 且主/WAL/SHM 无 note 明文，覆盖更新/清空；URL 拒绝测试断言无新行/旧值不变 |
| Major M23 | SSE 超时只在消费者轮询时生效，慢消费者可长期占用 permit 与上游连接；初版 `try_send` 在容量 8 填满时仍可能丢终止事件 | 改为固定墙钟 deadline 的独立驱动任务：持有 `SearchStream`、`OwnedSemaphorePermit` 与容量 8 有界 mpsc；非终止事件由 7 个信号量槽位限制，保留 1 个终止槽位，保证慢消费者下 `stream_timeout`/`stream_failed`/`done`/`error` 必达；`next_event()`、槽位获取与发送均同时监听 `sleep_until(deadline)` 和 `tx.closed()`；`AppState.sse_absolute_timeout_ms` 可注入测试超时 | server `sse_slow_consumer_deadline_releases_permit_and_cancels_upstream`：读首 chunk 后不再读，deadline 后 16 permit 恢复、`slow_active==0`、排空响应体见 `stream_timeout`；`sse_full_channel_slow_consumer_still_receives_timeout_terminal` 用 5 个快站填满非终止槽位后仍收到 `stream_timeout`；既有 SSE 认证/顺序/断开/429 测试通过 |
| Major M24 | CookieCloud 仅折叠 ≤3 段、`www.example.co.uk` 折叠成 `co.uk`；存储同步不兼容裸域/www 双向 | `fold_cookie_domain` 增加常见二级公共后缀表（`co.uk`/`com.cn`/`com.au` 等），命中时保留最后三段且公共后缀本身不折叠；`SiteRepo::sync_cookies_by_domain` 新增候选 helper，按父域逐个生成原值/去 `www.`/加 `www.` 并去重，精确匹配优先 | clients 新测试 `www.example.co.uk`/`sub.www.example.co.uk` 归组 `example.co.uk` 且无 `co.uk` key；storage 新测试裸域→www 站点、www→裸域站点、同时存在时精确站点优先，候选单测覆盖去重顺序 |
| Minor 1（C2 残余） | 登录重定向消息回显 `final_url.path()`；路径段内嵌 `token=SECRET` 只登记 key | 登录重定向改为静态 `站点重定向至登录页，请检查 Cookie`；路径段解析 `form_urlencoded` 后同时登记 key 与非空 value（含百分号解码值），保留常见固定词/纯数字过滤 | clients 登录重定向断言静态消息且不含 `/login.php`；`path_secret_collection_registers_embedded_query_values` 验证 `token=SECRET42`/编码值与错误脱敏无残留 |
| Minor 2（M18 残余） | `HDRip` 被 `declared.contains("hdr")` 误计为 HDR | `hdr_score` 的 declared 检查改用 `RE_HDR10_PLUS`/`RE_HDR` 词边界正则（与 raw 一致），不再裸 `contains("hdr")` | `dvdrip_and_hddvd_are_not_dolby_vision` 增加 `HDRip` 断言 `.hdr == 0` |
| Minor 3（M15 残余） | JSON 流式解析第 500 项之后用 `IgnoredAny` 跳过，尾部深嵌套/超宽对象绕过深度/key 上限 | 新增 `BoundedSkipSeed`/`BoundedSkipVisitor`，跳过时不构造 `Value`，递归强制 `MAX_JSON_DEPTH` 与 `MAX_JSON_OBJECT_KEYS`，超限返回 `nesting is too deep`/`too many keys` | `streaming_json_rejects_excessive_depth_and_object_keys` 新增 500 项后 70 层嵌套尾元素断言 `InvalidResponse` 且含 `nesting is too deep`；500 条截断既有测试保持通过 |
| Minor 4 | `.vault_key` 未加入忽略规则 | `.gitignore` 增加 `.vault_key` 与 `**/.vault_key` | `git check-ignore` 验证（根目录与子目录） |
| Minor 5（M17 残余） | 搜索加载站点先 `list_active()` 全表解密再截断 | 新增 `SiteRepo::list_active_limited(limit)`（SQL `LIMIT`）；无 `site_ids` 用 `LIMIT 65` 精确判断 >64 告警，有 `site_ids` 时逐 id 读取并去重/过滤启用/排序/截断，保持原 subset 语义 | storage `list_active_limited(64/0)` 顺序与数量测试；engine `site_limit_caps_search_at_sixty_four_sites`（70 站点）保持通过 |

第二轮残余风险：`url` 仍明文存储但已拒绝 query/fragment；旧库明文 `note`/凭据行按 fail-closed 处理，需离线迁移；CookieCloud 二级公共后缀为常见列表而非完整 PSL；SSE 测试通过 `sse_absolute_timeout_ms` 注入 800/1500 ms，真实 120 s 仅由默认值与引擎 90 s 预算约束；HTML 预扫描改用完整 html5ever 树构建 sink 后不再有手写 tokenizer/标签栈近似缺口，但预扫描仍会完整消费输入（超限后不再分配节点），且 RSS 基准高水位余量较小（见最新复跑数据）；后续如需进一步压低内存可复用 sink arena 或优化节点存储。
