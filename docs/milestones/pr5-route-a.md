# PR #5 — Route A 重构里程碑

**分支**：`refactor/omni-route-a`  
**基线**：`6c7c563`（Route A 重构前的提交）

本里程碑记录 OmniPilot Route A 净化的契约、实现、安全边界与实测门禁。

## 1. 范围与契约

### 1.1 全仓去旧品牌化

- 6 个 crate 由旧 `mp-*` 重命名为 `omni-*`；删除 3 个空壳 crate（agent/music/plugin）。
- 客户端日志前缀、Cookie 名、管理员邮箱、错误文案与文档残留清理。
- 旧响应壳 `ApiResponse`、旧路由（`/login/*`、`/system/global`、`/site/*` 单数路径、`/search/media/{source}-{id}` 等）全部移除。
- 旧版 v3 契约与阶段文档归档到 `docs/archive/`，标注 **Frozen reference**；当前契约以本文件与根 `README.md` 为准。

### 1.2 REST 契约

- 前缀 `/api/v1`；分页请求 `page` 1-based，`page_size` 默认 20、最大 200。
- 统一分页响应 `{items,total,page,page_size}`；统一错误响应 `{ code, message, details? }`，`details` 为可选字段（校验错误时出现，普通错误省略）。
- 404/405 fallback 返回同构 JSON；创建 `201`，删除/退出/优先级更新/清空缓存 `204`。
- 请求体与查询参数启用 `deny_unknown_fields`；旧字段（`pri`、`proxy`、`render`、`public`、`downloader`、`mtype`、`manual_paging`、`music_type` 等）返回 `422`。显式空 `sources=` 或 `sources=,` 返回 `422`；无参端点对任何查询串（含 `?token=`、`?foo=bar`）返回 `422`。
- 认证：`Authorization: Bearer`、`X-API-Key`、`HttpOnly` 资源 Cookie（`omnipilot_resource`）；拒绝 query `token`/`apikey`；旧 JWT claim（旧字段/旧格式）被防御性拒绝。`POST /auth/login` 只接受 `{username,password}`，返回 `{access_token,token_type:"Bearer",expires_in,user}` 并设置 Cookie；`POST /auth/logout` 返回 `204` 并清 Cookie。已启用 OTP（`is_otp=1`）的账号即使密码正确也返回 `401` 与 `{code:"mfa_required",message:"账号已启用二次验证，当前版本暂不支持 OTP 登录"}`，不签发 token/Cookie。
- 用户创建/更新请求不接受 `otp_secret`、`permissions`、`settings`；用户响应不再暴露无消费者的 `permissions`/`settings` 字段；新 schema 移除这两列，旧库迁移时丢弃，仓储不再写入。
- 媒体类型为强类型英文 `movie/tv/music/collection/unknown`；输入兼容中文别名，响应只输出规范英文。媒体详情/搜索仅支持 movie/tv，music/collection 返回 `422`。
- 系统设置键强制规范小写点分命名（1–128 字节，点分小写字母/数字/`_`/`-`），旧大写键与 `TMDB.API_KEY`/`Auth.Api_Token` 等返回 `422`。公开 allowlist 为 `tmdb.base_url`、`tmdb.language`、`douban.enabled`、`douban.base_url`、`cookiecloud.host`、`cookiecloud.blacklist`；其余键默认 AEAD 加密。敏感设置 GET：`configured=true` 时 `value` 为 `"[REDACTED]"`，`configured=false` 时 `value` 为 `null`；非敏感设置返回值。
- `GET /api/v1/sites` 按角色投影：超级管理员返回完整 `SiteRecord`（凭据字段脱敏），普通用户仅返回启用站点的 `SiteOption`（公开选项，不含凭据）。

### 1.3 数据与凭据迁移

- 新增 `0004_route_a_schema.sql`：删除旧表死列（含 `users.permissions/settings`）、`sites.priority`、`updated_at` Unix 秒、`site_statistics` 外键级联、`metadata_cache` 去除 provider；旧系统设置键映射到新命名空间，丢弃 `BANGUMI_*`、`*_IMAGE_DOMAIN`、`WALLPAPER_*` 与旧大写/无点分键；站点与统计域名按 `lower(trim(domain))` 归一化并去重；`sqlite_sequence` 在 DROP 旧表前保留 `users`/`sites`/`site_statistics` 高水位。
- 0001/0003 仅清理了历史品牌头部注释（0002 未改动）；`Database::init` 在运行迁移前，仅对精确匹配旧 SHA-384 校验和的 0001/0003 记录做校验和对齐，避免旧库因注释差异启动失败；其他漂移仍 fail-closed。
- `Database::init` 追踪本次启动是否刚应用 0004（或检测到旧表）；仅当本次刚升级 0004 或 data_dir 存在外部 `.credential_backfill_pending` 崩溃恢复标记（由程序以 `0600` 创建）时，才允许执行一次明文回填。回填前写入 pending 文件，只有 scrub 与完成标记全部成功后才删除 pending。
- `Database::migrate_credentials(&vault)` 分三阶段：
  1. 若 `schema_meta.credential_backfill_v1 = done`，只做全量校验（敏感设置/用户 OTP/站点凭据必须为 `enc:v1:` 且可用新 AAD 解密），禁止再加密任何明文；
  2. 无完成标记且存在升级许可/外部 pending 时，先执行只读 preflight：验证全部已有密文可解密（站点兼容旧 `site` AAD 并记录重加密），任何失败立即返回且数据库零改动；
  3. 单事务原子回填，提交后执行 `secure_delete + VACUUM + wal_checkpoint(TRUNCATE)`；checkpoint 在专用连接临时 `busy_timeout=100`（结束后恢复）并设 3 秒总墙钟硬限，仅当 `busy == 0` 才写入完成标记并删除 pending。常态启动（非刚升 0004 且无 pending）即使 `schema_meta` 行被删除或篡改，也绝不进入明文回填模式，只走严格 `validate_all_credentials`，明文/旧 AAD 篡改 fail-closed。
- 站点/用户/设置所有敏感字段 AEAD 加密，AAD 绑定表/列/行 ID；篡改或跨行搬运 fail-closed。测试包含错 key 不改库、原 key 可启动、外部 pending 标记存在时崩溃恢复重跑且 WAL/SHM 明文零残留、done 后明文/旧 AAD 篡改 fail-closed、done 后篡改明文并同时删除 `schema_meta` 仍 fail-closed（不洗白），以及 SQLite 文件与 WAL/SHM 明文凭据零残留扫描。

### 1.4 搜索与 SSE

- `SearchContext` 去除重复 `score`，总分在 `score_breakdown.total`；`TorrentInfo` 去除旧 MP 字段，新增 `site_priority`、`upload_factor`、`download_factor`、强类型 `category`。
- `SearchSourcePage.page` 改为 `site_page`（内部 0-based）；聚合搜索新增可选 `source_page`（1-based，默认 1），映射内部 `site_page = source_page - 1`，再按站点 `page_base`（默认 1）请求上游。`source_page` 非法时返回 422，`details` 的字段名为 `source_page`（不是 `page`）。
- 标题/媒体聚合搜索的 `page` 只对当前 `source_page` 的完整聚合结果做本地集合分页（`page` 为 1-based），`total` 为当前源页聚合结果总数（不是跨源页全局总数，除非上游提供真实全局分页）；完整结果存入 `SearchResultCache`。
- `GET /sites/{id}/resources` 的 `page` 只映射上游页，不再二次切片；仅按 `page_size` 截断单页展示，`total` 为当前上游页条目数。
- SSE 只接受资源 Cookie；事件 `start/site/result/done/error`，data-only JSON；8 槽有界通道、7 个非终止槽许可、绝对 deadline、终态超时事件预留槽、慢消费者/断连取消；并发上限 16，超限 `429` + `Retry-After`。轻量参数校验后立即记录 wall-clock deadline 并 acquire 并发许可，再在剩余预算内准备上游数据（满载时不触发 TMDB/站点请求）；SSE DTO 移除 `page`/`page_size`，只接受 `source_page`。
- 站点搜索最多 64 个站点、并发 8 个站点请求；显式 `site_ids` 先去重并截断到 64 再查库解密；默认全源通过 SQL `LIMIT 65` 有界读取。
- 缓存锁边界：`SearchResultCache` 槽位持有 `Arc<SearchLastContext>`，`get` 锁内仅做 Arc clone，权重用轻量字段长度估算（含 `EpisodeInfo.episode_type` 与 `MetaInfo.trace`），不在锁内做 `serde_json::to_vec`；`TorrentCache::list/update_identity` 锁内只读写 `Arc<str>`，JSON 序列化/反序列化移锁外；`update_identity` 用 generation CAS 写回，删除/清空后不复活、并发覆盖有限重试。
- 精确缓存边界：`SearchResultCache` 总量 4 MiB、单条 256 KiB、64 条、TTL 15 分钟（超过 256 条结果直接跳过）；`TorrentCache` 总量 4 MiB、2000 条、TTL 1 小时（JSON 载荷+固定常驻开销计重）；`SiteFilterCache` 128 条 FIFO、模式长度 ≤ 64 KiB、正则 size/dfa 上限各 1 MiB、无 TTL；`BoundedCache` 为 moka 容量上限（`OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY`，默认 2048）+ TTL 300 秒。
- `EventBus` 为有界事件总线，当前仅内部发布设置/站点/搜索事件；保留供后续下载/整理/Webhook 模块消费，当前没有这些模块。
- 媒体搜索成功后回填目标 `media_info` 并刷新种子缓存条目（每个站点上下文只写一次缓存），缓存携带 `media_source/media_id`。

### 1.5 媒体识别

- `MetaInfo.media_type` 使用 `omni_core::MediaType`；`MetaInfo.media_source` 规范输出 `tmdb`/`douban`（TMDB 不再输出 `themoviedb`），并保留动漫路径标签被动识别为 `bangumi`/`anilist`；golden fixture 重命名为 `metainfo_golden_cases.json`，407 条样本（路径 71、标题 336）全部保留。
- 删除无消费者的 `MetaInfo.content_variant` 与 `MetaInfo.restype` 字段；`trace` 为 `None` 时不再序列化。
- 识别热路径优化：空规则快速路径跳过 `CustomWordRules::apply` 的额外分配；`is_anime_title` 每标题只计算一次。行为不变，release 吞吐满足门禁。

## 2. 验收门禁

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo test --workspace` | **472 passed, 0 failed**（31 个测试目标，含单元、集成、CLI、迁移/凭据、REST、SSE、CookieCloud、限流） |
| `cargo test -p omni-meta --release --test throughput -- --nocapture` | **227,001 titles/sec**（200,000 次解析，0.881s，单核） |
| `python3 scripts/rss_benchmark.py` | PASS：稳态峰值 24.55 MB，增长 992 KB，运行期峰值 24.95 MB，恶意轮结束 25.00 MB |

### 2.1 安全/契约测试覆盖

- `omni-storage`：0001→0004 迁移演练（旧数据、旧键映射、旧 AAD 重加密、旧校验和兼容、废键丢弃、域名归一化、`sqlite_sequence` 高水位）、三阶段凭据迁移回归（错 key 原库不变/原 key 启动、有外部 pending 标记时无 done 重启 scrub 与 WAL 明文零残留、done 后明文/旧 AAD 篡改 fail-closed、删除 schema_meta 完成行后篡改明文仍 fail-closed（不洗白）、checkpoint 3 秒硬限）、设置默认加密与规范键校验、加密篡改 fail-closed、外键级联、分页、过期缓存、统计样本按数值时间裁剪。
- `omni-clients`：HTML 属性预扫描（`<div a0 … a2000>` 毫秒级拒绝、整页属性总量、引号感知、5 种注释关闭绕过拒绝、script/style/textarea 伪属性合法通过）、JSON 全局节点/字节预算（嵌套数组放大、9 MiB 字符串）。
- `omni-meta`：golden 语料、`media_source` 规范输出 `tmdb`/`douban`（动漫路径标签保留 `bangumi`/`anilist`）、删除 `restype`/`content_variant` 与 `trace` 省略契约。
- `omni-engine`：站点上限与显式 `site_ids` 截断、缓存锁边界与容量、权重估算含 `episode_type`/`trace`、`update_identity` generation CAS 不复活已删除/清空条目、目标匹配与单次缓存写入。
- `omni-server`：
  - `route_a_api.rs`：初始化/登录/退出、OTP fail-closed 与用户死写入面拒绝、Bearer/X-API-Key/Cookie、query 凭据拒绝、无参端点任何查询串 422、404/405 JSON fallback、敏感/自定义设置加密脱敏与规范键、用户 CRUD/分页/409、站点 CRUD/优先级/Cookie 加密/投影、站点测试/资源/统计。
  - `media_search_api.rs`：TMDB Mock 的识别/搜索/详情/季集、标题/媒体本地分页与 `source_page` 上游映射、站点资源单页截断、SSE `page`/`page_size` 拒绝、显式 `sources` 错误传播与空列表 422、标题搜索/最近上下文/种子缓存删除与清空、媒体搜索/重新识别、CookieCloud 同步汇总与仅变更站点事件、权限。
  - `sse_api.rs`：Cookie-only 鉴权、事件顺序与页面映射、媒体 SSE 目标回填、并发 429 且满载不请求 TMDB、断连释放许可并取消上游、绝对超时终态、满通道仍能投递预留超时事件、登录失败 429 + Retry-After。

### 2.2 RSS 基准方法

- release 二进制 `target/release/omnipilot`，独立临时 data-dir，2 轮预热 + 6 轮采样；15 ms 间隔 `ps -o rss=` 采样。
- 3 个本地 Mock 站点（NexusPHP HTML、Torznab RSS、Unit3D JSON，各 60 条/页），每轮：12 路并发标题搜索（`page_size=200`）+ 3 路并发 SSE（使用 `source_page` 语义，不带 `page`/`page_size`）+ 种子缓存删除/回填 + 站点 CRUD；最后执行 500 行、2000 层嵌套 HTML 的恶意轮。
- 门禁：稳态峰值 ≤ 25 MB、运行期峰值 ≤ 28 MB、稳态首末增长 < 2 MB。
- 实测：稳态峰值 **24.55 MB**，首末增长 **992 KB**，运行期采样峰值 **24.95 MB**，恶意轮结束 **25.00 MB**。RSS 数值受平台/分配器/测量时点影响，仅代表本次 macOS arm64 release 实测。

## 3. 残余边界与显式风险

- 本 PR 不交付 MCP server、下载/整理/订阅、音乐库与插件系统；旧空壳 crate 已删除，README 不宣称这些能力已实现。
- OTP 登录尚未实现：`is_otp=1` 账号 fail-closed 拒绝登录，且用户 API 不接受 `otp_secret` 写入；已有 OTP 密钥仅做加密迁移与保留。
- 标题/媒体搜索的 `total` 是“当前 `source_page` 聚合结果数”，不是跨上游页全局计数；SSE 事件流返回当前 `source_page` 全部结果，不做 `page_size` 切片。
- 敏感设置 `auth.api_token` 支持数据库加密存储；`OMNIPILOT_API_TOKEN` 为显式环境变量 break-glass 覆盖，部署方需控制环境变量读取权限。公开 allowlist 之外的设置键默认全部加密，新增公开键需显式更新 allowlist 并评审。
- 上游站点/媒体提供方（TMDB/豆瓣/CookieCloud）行为变化不受本仓库控制；测试使用本地 Mock 覆盖协议与失败路径，不保证真实第三方当前可用性。
- 迁移校验和对齐仅覆盖精确匹配的历史 0001/0003 校验和；若旧库迁移文件被其他版本改写过，仍会按 SQLx fail-closed 拒绝启动。凭据迁移完成标记写入前若进程崩溃，data_dir 的外部 pending 标记使下次启动可安全重跑一次 scrub；checkpoint 在 3 秒硬限内仍 busy 会拒绝写完成标记并启动失败。常态启动不会因 `schema_meta` 行被删除而重新进入明文回填。
- RSS 稳态峰值距离 25 MB 门禁余量约 0.45 MB；后续新增缓存或并发默认值需重新跑基准，不得仅凭单元测试放行。
