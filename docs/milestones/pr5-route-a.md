# PR #5 — Route A 重构里程碑

**分支**：`refactor/omni-route-a`  
**基线**：`6c7c563 feat(phase3): site indexer, streaming aggregated search, and AEAD credential vault (#4)`

本里程碑记录 OmniPilot Route A 净化的契约、实现、安全边界与实测门禁。

## 1. 范围与契约

### 1.1 全仓去旧品牌化

- 6 个 crate 由旧 `mp-*` 重命名为 `omni-*`；删除 3 个空壳 crate（agent/music/plugin）。
- 客户端日志前缀、Cookie 名、管理员邮箱、错误文案与文档残留清理。
- 旧响应壳 `ApiResponse`、旧路由（`/login/*`、`/system/global`、`/site/*` 单数路径、`/search/media/{source}-{id}` 等）全部移除。
- 旧版 v3 契约与阶段文档归档到 `docs/archive/`，标注 **Frozen reference**；当前契约以本文件与根 `README.md` 为准。

### 1.2 REST 契约

- 前缀 `/api/v1`；分页请求 `page` 1-based，`page_size` 默认 20、最大 200。
- 统一分页响应 `{items,total,page,page_size}`；统一错误响应 `{code,message,details?}`。
- 404/405 fallback 返回同构 JSON；创建 `201`，删除/退出/优先级更新/清空缓存 `204`。
- 请求体与查询参数启用 `deny_unknown_fields`；旧字段（`pri`、`proxy`、`render`、`public`、`downloader`、`mtype`、`manual_paging`、`music_type` 等）返回 `422`。
- 认证：`Authorization: Bearer`、`X-API-Key`、`HttpOnly` 资源 Cookie（`omnipilot_resource`）；拒绝 query `token`/`apikey`。`POST /auth/login` 只接受 `{username,password}`，返回 `{access_token,token_type:"Bearer",expires_in,user}` 并设置 Cookie；`POST /auth/logout` 返回 `204` 并清 Cookie。
- 媒体类型为强类型英文 `movie/tv/music/collection/unknown`；输入兼容中文别名，响应只输出规范英文。媒体详情/搜索仅支持 movie/tv，music/collection 返回 `422`。
- 敏感系统设置 GET 返回 `{key,sensitive:true,configured,value:"[REDACTED]"}`；非敏感设置返回值；写入敏感设置时数据库存 AEAD 密文。

### 1.3 数据与凭据迁移

- 新增 `0004_route_a_schema.sql`：删除旧表死列、`sites.priority`、`updated_at` Unix 秒、`site_statistics` 外键级联、`metadata_cache` 去除 provider、旧系统设置键映射到新命名空间。
- 0001–0003 仅清理历史品牌注释；`Database::init` 在运行迁移前，仅对精确匹配旧 SHA-384 校验和的 0001/0003 记录做校验和对齐，避免旧库因注释差异启动失败；其他漂移仍 fail-closed。
- `Database::migrate_credentials(&vault)` 在启动期处理旧明文系统设置、用户 OTP、旧 AAD `site:*` 密文（重加密为 `sites:*`）与旧明文站点凭据；有变更时执行 `secure_delete + VACUUM + WAL TRUNCATE`。
- 站点/用户/设置所有敏感字段 AEAD 加密，AAD 绑定表/列/行 ID；篡改或跨行搬运 fail-closed。测试包含 SQLite 文件与 WAL/SHM 明文凭据零残留扫描。

### 1.4 搜索与 SSE

- `SearchContext` 去除重复 `score`，总分在 `score_breakdown.total`；`TorrentInfo` 去除旧 MP 字段，新增 `site_priority`、`upload_factor`、`download_factor`、强类型 `category`。
- `SearchSourcePage.page` 改为 `site_page`（内部 0-based）；对外 `page` 1-based 映射为内部 `site_page = page - 1`，再按站点 `page_base`（默认 1）请求上游。
- 标题/媒体搜索使用同一 Route A 分页：服务端对当前源页聚合结果切片；`total` 为当前源页聚合结果数（不是跨源页全局总数，除非上游提供真实全局分页）。
- SSE 仅接受资源 Cookie；事件 `start/site/result/done/error`，data-only JSON；8 槽有界通道、7 个非终止槽许可、绝对 deadline、终态超时事件预留槽、慢消费者/断连取消；并发上限 16，超限 `429` + `Retry-After`。
- 媒体搜索成功后回填目标 `media_info` 并刷新种子缓存条目，缓存携带 `media_source/media_id`。

### 1.5 媒体识别

- `MetaInfo.media_type` 使用 `omni_core::MediaType`；golden fixture 重命名为 `metainfo_golden_cases.json`，407 条样本（路径 71、标题 336）全部保留。
- 识别热路径优化：空规则快速路径跳过 `CustomWordRules::apply` 的额外分配；`is_anime_title` 每标题只计算一次。行为不变，release 吞吐提升至门禁以上。

## 2. 验收门禁

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo test --workspace` | **442 passed, 0 failed**（25 个测试目标，含单元、集成、CLI、迁移/凭据、REST、SSE、CookieCloud、限流） |
| `cargo test -p omni-meta --release --test throughput -- --nocapture` | **227,601 titles/sec**（200,000 次解析，0.879s，单核） |
| `python3 scripts/rss_benchmark.py` | PASS：稳态峰值 24.27 MB，增长 288 KB，运行期峰值 24.72 MB，恶意轮结束 24.72 MB |

### 2.1 安全/契约测试覆盖

- `omni-storage`：0001→0004 迁移演练（旧数据、旧键映射、旧 AAD 重加密、旧校验和兼容）、WAL/SHM 明文零残留、加密篡改 fail-closed、外键级联、分页、过期缓存。
- `omni-server`：
  - `route_a_api.rs`：初始化/登录/退出、Bearer/X-API-Key/Cookie、query 凭据拒绝、404/405 JSON fallback、敏感设置脱敏与密文、用户 CRUD/分页/409、站点 CRUD/优先级/Cookie 加密/投影、站点测试/资源/统计。
  - `media_search_api.rs`：TMDB Mock 的识别/搜索/详情/季集、标题搜索/最近上下文/种子缓存删除与清空、媒体搜索/重新识别、CookieCloud 同步汇总与密文、权限。
  - `sse_api.rs`：Cookie-only 鉴权、事件顺序与页面映射、媒体 SSE 目标回填、并发 429、断连释放许可并取消上游、绝对超时终态、满通道仍能投递预留超时事件、登录失败 429 + Retry-After。

### 2.2 RSS 基准方法

- release 二进制 `target/release/omnipilot`，独立临时 data-dir，2 轮预热 + 6 轮采样；15 ms 间隔 `ps -o rss=` 采样。
- 3 个本地 Mock 站点（NexusPHP HTML、Torznab RSS、Unit3D JSON，各 60 条/页），每轮：12 路并发标题搜索（`page_size=200`）+ 3 路并发 SSE + 种子缓存删除/回填 + 站点 CRUD；最后执行 500 行、2000 层嵌套 HTML 的恶意轮。
- 门禁：稳态峰值 ≤ 25 MB、运行期峰值 ≤ 28 MB、稳态首末增长 < 2 MB。
- 实测：稳态峰值 **24.27 MB**，首末增长 **288 KB**，运行期采样峰值 **24.72 MB**，恶意轮结束 **24.72 MB**。RSS 数值受平台/分配器/测量时点影响，仅代表本次 macOS arm64 release 实测。

## 3. 残余边界与显式风险

- 本 PR 不交付 MCP server、下载/整理/订阅、音乐库与插件系统；旧空壳 crate 已删除，README 不宣称这些能力已实现。
- 标题/媒体搜索的 `total` 是“当前源页聚合结果数”，不是跨上游页全局计数；SSE 事件流返回当前源页全部结果，不做 `page_size` 切片。
- 敏感设置 `auth.api_token` 支持数据库加密存储；`OMNIPILOT_API_TOKEN` 为显式环境变量 break-glass 覆盖，部署方需控制环境变量读取权限。
- 上游站点/媒体提供方（TMDB/豆瓣/CookieCloud）行为变化不受本仓库控制；测试使用本地 Mock 覆盖协议与失败路径，不保证真实第三方当前可用性。
- 迁移校验和对齐仅覆盖精确匹配的历史 0001/0003 校验和；若旧库迁移文件被其他版本改写过，仍会按 SQLx fail-closed 拒绝启动。
- RSS 稳态峰值距离 25 MB 门禁余量约 0.7 MB；后续新增缓存或并发默认值需重新跑基准，不得仅凭单元测试放行。
