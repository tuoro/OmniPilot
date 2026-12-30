# OmniPilot

独立、纯 Rust 的媒体元数据识别与聚合搜索服务，对外提供现代 REST + SSE API（Route A）。
本仓库不再沿用旧版 v3 的响应壳、路由、数据库死列或品牌残留；当前交付的是可独立运行、可验证的 HTTP/SSE 核心。

## 已交付能力（Route A）

- **认证**：`GET/POST /api/v1/auth/initialization`、`POST /api/v1/auth/login`、`POST /api/v1/auth/logout`。支持 `Authorization: Bearer`、`X-API-Key` 与 `HttpOnly` 资源 Cookie；查询参数凭据一律拒绝。已启用 OTP 的账号登录 fail-closed 返回 `401` 与 `{code:"mfa_required"}`（当前版本不支持 OTP 登录）；用户创建/更新 API 不接受 `otp_secret`、`permissions`、`settings` 写入。
- **系统与用户**：`/api/v1/system/info`、`/api/v1/system/settings/{key}`（超级管理员）、`/api/v1/users` 与 `/api/v1/users/{id}`、`/api/v1/users/me`。设置键强制规范小写点分命名；除公开 allowlist（`tmdb.base_url`、`tmdb.language`、`douban.enabled`、`douban.base_url`、`cookiecloud.host`、`cookiecloud.blacklist`）外默认 AEAD 加密存储，敏感设置 GET：`configured=true` 时 `value` 返回 `"[REDACTED]"`，`configured=false` 时返回 `null`；用户响应不再暴露无消费者的 `permissions`/`settings` 字段。
- **媒体**：`/api/v1/media/recognize`、`/api/v1/media/recognize-path`、`/api/v1/media/search`、`/api/v1/media/{source}/{id}`、`/api/v1/media/tmdb/{id}/seasons` 与 `/seasons/{season}`。`MetaInfo.media_source` 规范输出 `tmdb`/`douban`；动漫路径标签仍被动识别为 `bangumi`/`anilist`。
- **站点**：`/api/v1/sites` 增删改查、`PUT /sites/priorities`、`PUT /sites/{id}/cookie`、`POST /sites/{id}/test`、`GET /sites/{id}/resources`、`POST /sites/cookiecloud/sync`、`GET /sites/statistics` 与 `/sites/statistics/{domain}`。`GET /api/v1/sites` 按角色投影：超级管理员返回完整 `SiteRecord`（凭据字段脱敏），普通用户仅返回启用站点的 `SiteOption`（公开选项，不含凭据）。
- **下载器与下载闭环**：`/api/v1/downloaders` 增删改查与 `/downloaders/{id}/test`（超管管理，凭据 AEAD 加密落盘且响应脱敏；普通用户仅见启用选项）；`/api/v1/downloads` 实时进度聚合、`/downloads/history` 持久化历史、`POST /downloads` 推送（magnet 或 `torrent_cache`，HTTP(S) 种子链接强制站点同源 + 启用校验，普通用户禁止裸链接）、任务暂停/恢复/更新/删除。原生支持 qBittorrent WebUI v2 与 Transmission JSON-RPC（`FuturesUnordered` 并发聚合、单下载器超时隔离、有界会话缓存与 30 分钟 TTL、403/409 单次重试），纯 Rust Bencode 解析器提取精确 SHA-1/SHA-256 info hash；完整支持 BEP 52 v2-only 与 hybrid 种子：严格校验 `meta version`/`piece length`（≥16 KiB 且为 2 的幂）/递归 `file tree`（`pieces root` 32 字节、空文件可省略、文件数上限 100,000、深度 64、路径段安全校验），v2-only 主 hash 为 64 位 SHA-256，hybrid 保留 v1 SHA-1 主 hash 与 64 位 `info_hash_v2`（兼容 BEP 47 padding 大小差异），下载器匹配同时支持 40 位候选前缀。
- **媒体服务器、整理转移与订阅（Phase 5）**：`/api/v1/media-servers` 增删改查与 `/test`、`/refresh`（Emby/Jellyfin/Plex 原生客户端；API Key AEAD 加密落盘且响应脱敏，普通用户仅见启用选项）；`/api/v1/watchers`（超管）与 `/scan`、`/api/v1/transfers`（列表/`run`/`rollback`）支持硬链接/符号链接/复制/移动、模板重命名、覆盖策略、NFO 与封面、完成后刷新媒体服务器；`/api/v1/subscriptions` 增删改查、暂停/恢复、立即检查，后台调度器按到期时间检查并按集补全、媒体库已存在自动跳过，普通用户按 `user_id` 隔离。
- **搜索**：`GET /api/v1/search/title`、`/search/title/stream`、`/search/media/{source}/{id}`、`/search/media/{source}/{id}/stream`、`/search/last`、`/search/last/context`。
- **种子缓存**：`GET/DELETE /api/v1/torrents/cache`、`DELETE /torrents/cache/{domain}/{hash}`、`POST /torrents/cache/{domain}/{hash}/reidentify`。
- **健康检查**：根路径 `GET /health/live`、`GET /health/ready`。

### API 契约

- **统一分页体**：`{ "items": [...], "total": n, "page": 1, "page_size": 20 }`；`page` 为 1-based，`page_size` 默认 20、最大 200。
- **搜索分页**：标题/媒体聚合搜索的 `page` 只做本地集合切片，可选 `source_page`（默认 1）映射上游页；`total` 为当前 `source_page` 的聚合结果总数。`/sites/{id}/resources` 的 `page` 只映射上游页，不再二次切片，`page_size` 仅截断单页展示。SSE 只接受 `source_page`，拒绝 `page`/`page_size`。
- **统一错误体**：`{ "code": "...", "message": "...", "details"?: [...] }`，`details` 为可选字段（校验错误时出现，普通错误省略）；404 与 405 fallback 同样返回 JSON。
- **状态码**：创建返回 `201`，删除/退出/优先级更新返回 `204`，重复/冲突返回 `409`，校验失败返回 `422`，未认证 `401`，权限不足 `403`，限流 `429` + `Retry-After`。
- **媒体类型**：强类型英文 `movie` / `tv` / `music` / `collection` / `unknown`；查询输入兼容中文别名，响应只输出规范英文。
- **SSE**：仅接受资源 Cookie；事件为 `data: {"type":"start"|"site"|"result"|"done"|"error",...}`。有界通道、绝对超时、慢消费者与断连取消、并发上限 16（超限返回 `429`）。
- **严格参数**：请求体/查询参数拒绝未知字段；已删除的旧参数与旧字段返回 `422`。显式 `sources=` 或 `sources=,` 等空列表返回 `422`；无参端点对任何查询串（包括 `?token=`、`?foo=bar`）返回 `422`。

## 架构

| crate | 职责 |
| --- | --- |
| `omni-core` | 配置、统一错误、`MediaType`、`Page`、有界事件总线 `EventBus`/`OmniEvent` |
| `omni-meta` | 零回溯媒体识别（正则 + Aho-Corasick），标题/路径识别与自定义词规则 |
| `omni-storage` | SQLite WAL 仓储、0004 规范化迁移与 0007 整理订阅迁移、全凭据 AEAD 保管库、启动期凭据迁移与明文清理 |
| `omni-clients` | TMDB/豆瓣/站点 HTTP 客户端、NexusPHP/JSON/Torznab 站点索引、Emby/Jellyfin/Plex 媒体服务器客户端、CookieCloud、缓存与熔断 |
| `omni-engine` | 标题/媒体聚合搜索、SSE 事件流、确定性评分、种子缓存与重新识别、NFO 生成、整理转移与回滚、目录监控、订阅检查与调度 |
| `omni-music` | 纯 Rust 音频标签解析、音乐目录扫描、文件整理与 AudioDB/MusicBrainz 刮削客户端 |
| `omni-agent` | 原生 MCP Server：Scoped API Key、强类型权限、工具最小暴露、限流与审计、输出脱敏 |
| `omni-plugin` | 五个内置可开关模块、通知渠道与外部 Webhook；复用 DNS-pinned + 禁代理/禁重定向外部请求安全边界 |
| `omni-server` | Axum REST/SSE 服务、认证/授权、统一错误、限流与优雅停机；二进制名 `omnipilot` |

## 安全与资源边界

- 工作区禁止 `unsafe`，`clippy::unwrap_used` 与 `clippy::mem_forget` 为 deny；全局分配器为 mimalloc；许可证 GPL-3.0-only。
- 用户密码使用 Argon2id（全局并发信号量 2），登录失败指数退避；`LoginThrottle` 为单互斥锁有界结构（无分片，固定统计窗口）；登录与 MCP 限流键均使用经可信代理链解析后的客户端 IP。
- 站点凭据、用户 OTP、系统敏感设置全部 AEAD 加密；AAD 绑定表/列/行主键，篡改或跨行搬运 fail-closed。旧 JWT claim 被防御性拒绝。启动期凭据迁移分三阶段：只读 preflight 验证全部已有密文（错 key 不改库）、单事务回填、`secure_delete + VACUUM + WAL TRUNCATE`（checkpoint `busy == 0`，checkpoint 总墙钟硬限 3 秒且专用连接临时 `busy_timeout=100` 后恢复）全部成功后才写 `schema_meta.credential_backfill_v1=done`。仅当本次启动刚应用 0004 迁移或 data_dir 中存在外部 `.credential_backfill_pending` 崩溃恢复标记（由程序以 `0600` 创建）时允许一次明文回填；执行前写 pending，全部成功后删除 pending。常态启动即使 `schema_meta` 行被删除或篡改也绝不进入明文回填，只做严格 `validate_all_credentials`，明文/旧 AAD 篡改 fail-closed。0004 迁移丢弃 `BANGUMI_*`、`*_IMAGE_DOMAIN`、`WALLPAPER_*` 废键，归一化域名小写并保留 `users`/`sites`/`site_statistics` 的 `sqlite_sequence` 高水位；0001/0003 仅清理了历史品牌头部注释（0002 未改动），升级旧库时按精确旧 SHA-384 校验和对齐，其他漂移仍 fail-closed。
- 错误响应摘要先零分配跳过前导 ASCII 空白，再取 `64 KiB + max_secret_len` UTF-8 安全窗口完成精确凭据脱敏，最后截断到 256 字符；杜绝前导空白把 API Key 挤出窗口造成前缀泄漏。
- 封面 URL 默认只允许公网：相对路径固定映射 TMDB 图片域；绝对 `http(s)` URL 拒绝回环/私网/链路本地/未指定/ULA/保留地址，域名在请求前经 `lookup_host` 校验全部解析结果为全局公网 IP；共享客户端仅允许同源重定向；测试夹具需显式 `with_private_artwork_for_tests` 才允许回环（生产默认严格禁止）。
- 转移目标最终扩展名必须是 `MEDIA_EXTENSIONS` 白名单成员（创建/更新模板与渲染后、执行前双重校验）；NFO/封面写入前再次断言路径不等于目标视频；NFO 文本节点剥离非法 XML 1.0 控制字符，路径变量按 UTF-8 安全 200 字节预算截断。
- 错误摘要按 UTF-8 字符零分配跳过全部前导 Unicode 空白（含 VT/NBSP/全角空格）后再取 `64 KiB + max_secret_len` 窗口，仅 `trim_end`，精确脱敏→通用脱敏→256 字符截断。
- 订阅每次写操作（PATCH/pause/resume/检查 CAS）在同一 `BEGIN IMMEDIATE` 事务内令 `updated_at` 严格单调递增，杜绝同秒 PATCH 绕过 CAS；`Completed` 为不可逆终态，暂停/恢复/改状态统一 409。
- 封面下载对 `lookup_host` 加 5 秒超时，校验全部解析为公网地址后用 `reqwest::ClientBuilder::resolve_to_addrs` 固定连接目标、禁用重定向（302 跳回环也零命中）并显式 `.no_proxy()`（宿主 `HTTP(S)_PROXY` 不可绕过 DNS Pinning）；NFO 的 `uniqueid`/`thumb` 等全部文本节点统一净化非法 XML 控制字符。
- watcher 的有界 recent 去重表（1024 条/10 秒）跨 generation 共享、仅 shutdown 清空；worker 完成转移后以完成时刻刷新 `(path, size)`，reload 迁移 pending 时过滤重复路径，杜绝慢转移期间重复事件产生多余 `Skipped` 记录；自动转移前按规范源路径 + 大小查询持久化 `transfer_records`（completed/skipped/rolled_back），首次启动/重启重放历史事件不重复转移，大小变化或新文件仍正常触发。
- 监控规则活跃时校验 `target <-> source` 双向跨规则重叠；事件匹配全局排除任一活跃规则的 `target_dir` 子树；watcher 空载（0 活跃目录）不初始化 notify/不拉起任务，新增目录后 reload 即时启动。
- watcher 重载/停机先停 dispatcher 再等 workers：正在执行的 `transfer_file` 不再被 `select!` 半途丢弃，会写完 NFO/封面与 Completed 记录；未开始任务回流新 generation，超时才 abort。
- Argon2 哈希/校验在拿到容量 2 的许可后启动专用 OS 线程（`omni-argon2`）并经 oneshot 返回，空闲 0 线程，彻底不受 Tokio `spawn_blocking` 池耗尽影响；调度器停机允许已进入推种的检查在宽限期完成 upsert + CAS 写回。
- 媒体服务器 API Key 经 AEAD 加密（AAD 绑定 `media_servers.api_key` 与行主键），读取非 `enc:v1:` fail-closed，列表选项不解密；Key 仅走 `X-Emby-Token`/`X-Plex-Token` 请求头，不进入 URL；PATCH 缺省或 `"[REDACTED]"` 统一哨兵保留旧密文、`null` 清空；每个服务器独立熔断与 `Semaphore(4)`，注册表容量 64、空闲 30 分钟过期，变更后立即驱逐。
- 整理转移：源/目标根 canonicalize 后校验边界，拒绝 `..`、绝对路径、非媒体/临时后缀、符号链接源与父链符号链接；模板变量清洗 + 逐段校验（空段/点段/Windows 保留名/尾点）；`Move` 跨文件系统使用临时文件 + `sync_all` + 原子重命名；回滚仅允许 `completed` 记录并再次校验目标位于 `target_dir` 内。
- 目录监控：notify 回调只 `try_send` 有界通道（256）；单 dispatcher 去抖（pending 上限 1024、最长 600 秒、同路径同大小 10 秒去重窗口）+ 任务队列 64 + 2 个 worker；`scan` 不跟随符号链接、深度 ≤ 16、单次 ≤ 2000 条；`reload/shutdown` 等待旧任务退出。
- 订阅：`update/delete` 在 SQL 中同时绑定 `id + user_id` 原子隔离，越权返回 404；`CheckGuard` 防止同一订阅并发检查重复推种；已完成订阅不再搜索/推种，暂停检查返回 409；调度器单循环 + `FuturesUnordered` + `Semaphore(并发上限)`，默认 60 秒 tick、批量 16、并发 2，优雅停机等待退出。
- HTML 解析在调用 html5ever 前做线性、引号感知的属性预扫描（单标签 ≤ 64、整页 ≤ 100,000 属性），并感知 HTML5 注释关闭形态（`<!-->`/`<!--->`/`-->`/`--!>`）与 raw-text/RCDATA 元素（script/style/textarea/title/xmp/iframe/noembed/noframes/noscript）；JSON 解析对保留节点（≤ 20,000）与估算字节（≤ 8 MiB）设置全局预算；上游响应上限 4 MiB；重定向仅允许同源。
- SSE 在轻量参数校验后立即记录 wall-clock deadline 并 acquire 并发许可（上限 16，满载直接 `429` 且不触发上游），再在剩余预算内准备数据；`site_ids` 去重后先截断到 64 再查库解密；SSE 使用绝对 deadline 与预留终态槽，防止慢消费者阻塞终态。
- 缓存锁边界：`SearchResultCache` 槽位持有 `Arc<SearchLastContext>`，`get` 锁内仅 Arc clone，权重用轻量字段长度估算（含 episode_type 与 trace）；`TorrentCache::list/update_identity` 锁内只读写 `Arc<str>`，JSON 编解码在锁外完成；`update_identity` 带 generation CAS，删除/清空后绝不复活。
- 精确缓存边界：`SearchResultCache` 总量 4 MiB、单条 256 KiB、64 条、TTL 15 分钟（超过 256 条结果直接跳过）；`TorrentCache` 总量 4 MiB、2000 条、TTL 1 小时（按 JSON 载荷+固定常驻开销计重）；`SiteFilterCache` 128 条 FIFO、模式长度 ≤ 64 KiB、正则 size/dfa 上限各 1 MiB、无 TTL；`BoundedCache` 为 moka 容量上限（`OMNIPILOT_CONFIG_CACHE_MAX_CAPACITY`，默认 2048）+ TTL 300 秒。搜索最多 64 个站点、并发 8 个站点请求。
- 脱敏统一：全仓只使用 `omni_core::REDACTED` 唯一权威常量（`"[REDACTED]"`，含闭合方括号），不保留旧版缺失闭合方括号的兼容分支；日志、Debug、错误响应、媒体服务器哨兵与工具输出全部引用同一常量，方括号包裹值（如 `api_key=[secret]`）完整消费到配对 `]` 后只输出单个哨兵，避免下游 URL 扫描提前终止泄漏后续参数。
- 反向代理信任边界：`OMNIPILOT_TRUSTED_PROXIES` 为逗号分隔的 IP/CIDR（支持 IPv4/IPv6，单 IP 视为 `/32` 或 `/128`）；默认空集合 fail-closed，完全忽略 `X-Forwarded-For` 与 `X-Forwarded-Proto`。启动期严格拒绝空条目/首尾逗号、hostname、zone id、非法前缀、`0.0.0.0/0`/`::/0` 与 IPv4-mapped IPv6 CIDR；IP 统一经 `to_canonical()` 归一化。仅当直连 peer 命中可信集合时，登录限流与 MCP 限流才按逆序遍历全部 XFF 头/逗号 token（最多 64 跳，畸形 token 回退最后一个可信跳）解析客户端 IP，资源 Cookie 的 `Secure` 才采信合并后的 XFP（≤ 16 token 且全部为 `http`/`https`，否则 fail-closed）；不读取 `Forwarded`/`X-Real-IP`。
- 认证头 fail-closed：`Authorization` 与 `X-API-Key` 按“恰好一个且 UTF-8 合法”读取，重复头或非 UTF-8 直接 401（可选认证返回 `None`），绝不挑选其中一个或降级回退 Cookie；logout/refresh 遇到重复 `Authorization` 不撤销、不刷新。
- 超管裸 HTTP `.torrent` 链接：仅超级管理员可用，且固定走 `external_get`（仅公网地址、DNS pinning、禁止重定向与宿主代理、4 MiB 上限、20 秒总预算、独立 `ProviderKind::External`）；私网/回环/云元数据/重定向映射为 4xx，不伪装成 502，错误响应不回显 URL/passkey/上游响应体。局域网源（Jackett/Prowlarr 等）必须由管理员显式配置 Site 并使用 `site_id`。
- 设置写入校验：`cookiecloud.blacklist` 仅允许 `null`/字符串/数组，数组最多 64 个字符串元素且不按逗号再拆分，字符串按逗号拆分；每项 trim 后 ≤ 253 字节、有效条目总字节 ≤ 16192，非字符串数组元素 422 精确定位 `["body","value",i]`，写入保持原存储形态、读时继续宽松兼容旧库/env；`auth.api_token` 拒绝全空白及含首尾空白的值；`tmdb.api_key`/`tmdb.bearer_token` 的空串或纯空白与 `null` 对齐为清除（落库 NULL、运行时回退 env/默认值、GET `configured=false`）。
- 唯一共享传输层与原子配置提交：组合根 `AppState` 启动时显式构造全进程唯一的 `HttpClient`（全局并发 16、单源并发 8），注入刮削器（`MediaScraper::with_http_client`）、搜索/下载/转移/订阅/音乐/插件与 `state.http`，生产路径不再使用内部自建客户端的便捷构造器；`tmdb.*`/`douban.*`/`music.*` 写入与删除均在对应配置锁内先读取 DB（存储读取错误向上传播）、应用本次覆盖并合并 env fallback、预构建并校验候选运行态，成功后才写库、失效缓存、不可失败安装并发布事件，预构建失败返回 422 且 DB/运行态/事件均不变；无实质变化的安装直接 no-op 不递增 generation，`HttpClient` 连接池与站点/下载器/媒体服务器控制状态全程保留。音乐刮削的 MusicBrainz/TheAudioDB 客户端由单把 `RwLock<Arc<MusicClients>>` 成对原子替换，消除混合代际快照。
- CookieCloud 精准同步：事务内逐站点解密现有 cookie（解密失败回滚事务并返回存储错误，绝不覆盖），仅明文变化时加密 UPDATE（禁用站点同样更新）并返回 `CookieSyncChange { site_id, domain, is_active }`；仅对实际变更且启用的站点淘汰限流/熔断控制状态，所有变更站点发布 `site_updated` 事件，`updated_sites` 精确等于明文变更数；相同明文跳过写库、不刷新 `updated_at`。
- `EventBus` 为有界事件总线，当前内部发布设置/站点/搜索/下载/转移/订阅事件；仍保留供后续 Webhook 等模块消费。

## 快速开始

```bash
cargo build --release -p omni-server
./target/release/omnipilot serve --host 127.0.0.1 --port 8000 --data-dir ./data
```

首次启动后：

```bash
curl -s http://127.0.0.1:8000/health/live
curl -s http://127.0.0.1:8000/api/v1/system/info
```

初始化与登录示例：

```bash
curl -s -X POST http://127.0.0.1:8000/api/v1/auth/initialization \
  -H 'content-type: application/json' \
  -d '{"username":"admin","password":"<strong-password>","confirm_password":"<strong-password>","api_key":"<api-key>"}'

curl -s -X POST http://127.0.0.1:8000/api/v1/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"admin","password":"<strong-password>"}'
```

生产部署请显式提供 `OMNIPILOT_SECRET_KEY`、`OMNIPILOT_RESOURCE_SECRET_KEY`、`OMNIPILOT_VAULT_KEY`（或允许服务在数据目录持久化生成的密钥文件），并妥善保护数据目录。部署在反向代理之后时，用 `OMNIPILOT_TRUSTED_PROXIES=10.0.0.0/8,127.0.0.1` 这类逗号分隔 IP/CIDR 显式声明可信代理；未配置时不信任任何 `X-Forwarded-*`。

## 验证与基准

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p omni-meta --release --test throughput -- --nocapture
cargo build --release -p omni-server && cargo run --release -p omni-server --example rss_benchmark -- --rounds 6 --warmup-rounds 2
```

当前环境（macOS arm64，release，thin LTO）实测：

| 指标 | 结果 |
| --- | --- |
| 工作区测试 | **907 passed, 0 failed**（含 Bencode/InfoHash 向量、BEP 52 `file tree` v2-only/hybrid 与 `path.utf-8` 对称校验、qBittorrent/Transmission v2-only 64 位 hash 与 40 位候选前缀全链路、AEAD 落盘、Mock 下载器全链路、媒体服务器/转移/监控/订阅闭环、唯一共享 `HttpClient` 与原子配置提交、CookieCloud 精准变更检测、Fix Round 1/2/3/4 并发/SSRF/路径/XML/DNS Pinning/代理绕过/跨 generation 与持久化去重安全回归、P0 端到端闭环，以及外部评审加固轮次：方括号/花括号对象值按行/跨行延展单趟配对脱敏与 URL 连续闭合符扫描、长/多行 JSON 数组与未闭合引号线性脱敏、统一 `omni_core::REDACTED`、可信代理边界与 mapped IPv6/主机位 CIDR 拒绝、左侧非 UTF-8 XFF 隔离、认证头组合 fail-closed、黑名单写时校验与控制字符拒绝、API Token 统一校验、camelCase 脱敏与裸链公网边界、JSON 冒号后换行/全冒号头 HTTP obs-fold 折叠头精确脱敏、全仓统一 `omni_core::is_sensitive_key` 敏感键判定与 `is_sensitive_text_key` 结构化/自由文本分流、敏感词掩码自洽与 JSON 转义/超长键脱敏、多行截断 JSON/缩进续行与未闭合引号线性脱敏、长词根子串复合键与 `private` 布尔标志按值区分、非 JSON 定界符前缀值完整脱敏与嵌套方括号线性推进、`private_key` 等凭据键优先于 `private` 布尔快路径） |
| `omni-meta` release 单核吞吐 | **227,001 标题/秒**（200,000 次解析，0.881s） |
| RSS 稳态峰值（2 轮预热 + 6 轮采样） | **29.17–29.70 MB**（最近一次 29.70 MB；同环境基线 29.38 MB；脚本默认 26 MB 预算在本机基线亦未通过） |
| 稳态首末增长 | **112–656 KB**（最近一次 656 KB，< 2 MB） |
| 运行期采样峰值（含 500 行嵌套 HTML 恶意轮） | **30.06–30.31 MB**（≤ 32 MB） |
| 恶意轮结束 RSS | **30.36 MB** |

> 基准示例（`crates/omni-server/examples/rss_benchmark.rs`，纯 Rust，零 Python 依赖）使用 3 个本地 Mock 站点（HTML/RSS/JSON，各 60 条）与有状态 Mock qBittorrent/Transmission 下载器，每轮 12 路并发标题搜索 + 3 路并发 SSE + 种子缓存删除/回填 + 站点 CRUD + 下载器推送/进度/暂停/恢复/更新/删除回合，最后执行 500 行、2000 层嵌套 HTML 的恶意轮。支持 `--rounds`、`--warmup-rounds`、`--steady-budget-mb`、`--peak-budget-mb`、`--growth-budget-mb` 与 `--server-bin` 参数；RSS 数值受平台、分配器与测量时点影响，仅代表本次实测。完整方法、门禁与残余风险见 [Phase 5 里程碑](docs/milestones/phase-5.md)、[Phase 4 里程碑](docs/milestones/phase-4.md)、[PR #5 Route A 里程碑](docs/milestones/pr5-route-a.md) 与 [P0 地基加固里程碑](docs/milestones/p0-hardening.md)。

## 文档

- [Phase 5 媒体服务器、整理转移、目录监控与订阅调度里程碑](docs/milestones/phase-5.md)
- [Phase 4 下载器与「搜・刮・下」闭环里程碑](docs/milestones/phase-4.md)
- [PR #5 Route A 里程碑与验收](docs/milestones/pr5-route-a.md)
- [P0 地基加固里程碑](docs/milestones/p0-hardening.md)
- 历史冻结参考（仅供对照，不代表当前契约）：
  - [旧上游 v3 契约基线](docs/archive/v3-contract.md)
  - [媒体识别黄金夹具来源](docs/archive/upstream-metainfo-fixtures.md)
  - [Phase 1](docs/archive/phase-1.md)、[Phase 2](docs/archive/phase-2.md)、[Phase 3](docs/archive/phase-3.md)

## License

Licensed under [GNU General Public License v3.0](LICENSE).
