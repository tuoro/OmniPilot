# Phase 5 — 媒体服务器、整理转移、目录监控与订阅调度（里程碑 #4）

**分支**：`feat/p5-transfer-subscribe`  
**基线**：`bba0331`  
**提交身份**：`tuoro`

本里程碑在纯 `omni-*` Route A 架构上交付：`0007` 迁移与四个新仓储、Emby/Jellyfin/Plex 原生客户端、NFO 生成与封面下载、`TransferService` 整理转移与回滚、`DirectoryWatcher` 目录监控、`SubscriptionService` 订阅检查与 `SubscriptionScheduler` 定时调度，以及对应的 Route A API、事件、测试与文档。

## 1. 数据层（`omni-storage`）

### 1.1 迁移 `0007_transfer_and_subscribe.sql`

严格保持**四张表**：

- `media_servers`：`id, name, kind('emby'|'jellyfin'|'plex'), base_url, api_key, is_active, timeout_secs, created_at, updated_at`。
  - 名称不区分大小写唯一；`api_key` 经 `CredentialVault::encrypt_field("media_servers", "api_key", id, ...)` 加密，AAD 为 `omnipilot:v1:media_servers:api_key:{id}`。
- `watch_directories`：`id, name, source_dir, target_dir, transfer_mode('hardlink'|'symlink'|'copy'|'move'), media_type, rename_template, overwrite_mode('skip'|'overwrite_larger'|'overwrite'), scrape_nfo, download_artwork, auto_refresh_media_servers, is_active, created_at, updated_at`。
- `transfer_records`：`id, watch_directory_id, user_id, source_path, target_path, file_size, media_type, media_source, media_id, title, year, season, episode, status('pending'|'completed'|'skipped'|'failed'|'rolled_back'), nfo_written, artwork_written, error_message, created_at, updated_at`；`watch_directory_id ON DELETE SET NULL`、`user_id ON DELETE SET NULL`，保留历史记录。
- `subscriptions`：`id, user_id, title, media_type, media_source, media_id, year, season, episode_offset, total_episodes, downloaded_episodes(JSON), quality_filter, resolution_filter, site_ids(JSON), downloader_id, save_path, status('active'|'paused'|'completed'), check_interval_secs, last_checked_at, next_check_at, last_error, created_at, updated_at`。
  - 部分唯一索引 `ux_subscriptions_active ON subscriptions(user_id, media_source, media_id, COALESCE(season, -1)) WHERE status <> 'completed'`：同一用户同一媒体（同季）最多一个未完成订阅；仓储在 `BEGIN IMMEDIATE` 事务内先查重，唯一索引兜底并发。

### 1.2 仓储与校验

- `MediaServerRecord` 自定义 `Debug`/`Serialize`：非空 `api_key` 输出统一脱敏占位符（旧说明为 `"[REDACTED"`，已在后续 PR #12 统一为 `omni_core::REDACTED` / `[REDACTED]`），空值输出 `null`。读取时非 `enc:v1:` 前缀 fail-closed；`PATCH` 缺省或统一脱敏占位符 `[REDACTED]` 保留旧密文，`null` 清空，新值重新加密。`list_active_options_page` 只返回 `id/name/kind`，**不解密密钥**。
- `WatchDirectoryRepo`：`validate_watch_path` 要求绝对路径、无 `..`、无控制字符；`validate_rename_template` 仅允许 `{title}{year}{season}{episode}{ext}`，季/集支持 `:0N` 宽度 1..=6，禁止 `\`、空段、点段与控制字符。
- `TransferRecordRepo`：分页列表支持 `user_filter` 与状态过滤；状态机只允许 `pending → completed/skipped/failed`、`completed → rolled_back`。
- `SubscriptionRepo`：`update(id, owner, ..)` / `delete(id, owner)` 在 SQL 中同时绑定 `id + user_id` 实现原子隔离；`list_due(now, batch)` 仅返回 `active` 且 `next_check_at <= now` 的订阅；`downloaded_episodes` 排序去重且有界（1000 集、集号 1..=10000）；`site_ids` 有界 200 且必须为正整数；检查间隔 300..=604800 秒；总集数 1..=1000，且必须大于集数偏移。
- `credential_migration::validate_all_credentials` 增加 `media_servers.api_key` 的 fail-closed 校验；无历史明文列，不做回填。

## 2. 客户端（`omni-clients`）

### 2.1 媒体服务器客户端

- `ProviderKind::MediaServer` 独立熔断与信号量；`HttpClient::media_server_request` 固定顺序：单服务器 `Semaphore(4)` → 数据源 → 全局；4 MiB 响应上限；非 2xx 错误经 `truncate_for_message` 精确脱敏；404 归一化为 `NotFound`。
- `MediaServerControlRegistry`：`moka` 容量 64、空闲 30 分钟过期；按服务器隔离熔断器与并发信号量；PATCH/DELETE 后立即 `evict_media_server(id)`。
- `MediaServerClient`：`base_url` 经 `validate_base_url` 校验；API Key 存入 `Zeroizing`；`Debug` 脱敏。
  - Emby/Jellyfin：`GET /System/Info` 测试连接；`POST /Library/Refresh` 刷新；`GET /Items` 以 `AnyProviderIdEquals=tmdb.<id>` + 标题/年份回退判存；认证头 `X-Emby-Token`。
  - Plex：`GET /identity`（缺 `friendlyName` 时回退 `GET /`）；`GET /library/sections/all/refresh`；`GET /library/all` 失败回退 `GET /hubs/search`，支持 `tmdb://` 与 `com.plexapp.agents.themoviedb://` guid 及标题/年份；认证头 `X-Plex-Token`。
  - API Key 一律走请求头，绝不进入 URL；`is_sensitive_header` 与 `collect_media_server_secrets` 覆盖 `x-emby-token`/`x-plex-token`。

## 3. 引擎（`omni-engine`）

### 3.1 NFO 与封面

- `build_nfo_xml(meta, media, season, episode)`：`quick-xml` Writer 生成 `<movie>` / `<episodedetails>`，含标题、plot、年份、评分、TMDB/IMDB ID、`uniqueid`、类型、`thumb`/`fanart`；文本经 XML 转义。
- `nfo_path_for` 与 `artwork_paths` 生成与目标文件同目录的 `.nfo`、`poster.jpg`、`fanart.jpg`；`artwork_url` 将 `/path` 映射到 TMDB 图片地址，绝对地址必须通过 `validate_base_url`。
- NFO 与封面均为 best-effort：失败只记录告警，不阻断转移；写入走临时文件 + 原子重命名。

### 3.2 转移引擎 `TransferService`

- `transfer_file(watch_id, source_path, user_id)`：源与目标根均 canonicalize，源必须严格位于 `source_dir` 内；拒绝 `..`、绝对路径、非媒体后缀、临时后缀（`.part`/`.tmp`/`.!qB` 等）、目录与符号链接源。
- 模板渲染：从识别出的 `MetaInfo` 取 `{title}{year}{season}{episode}{ext}`；变量清洗把 `/ \ : < > " | ? *` 与控制字符折叠为空格并 trim，按 UTF-8 安全 200 字节预算截断；逐段校验拒绝空段、`.`/`..`、Windows 保留名与尾点；模板最终扩展名与渲染后目标扩展名必须属于 `MEDIA_EXTENSIONS`（拒绝 `{title}.nfo`、`poster.jpg` 等），缺必需变量返回 `InvalidInput` 且不创建记录。
- 逐段创建目标父目录，拒绝任何符号链接父链，并校验 canonical 目标仍位于 `target_dir` 内；目标已存在时按 `Skip` / `OverwriteLarger`（仅源严格更大才替换）/ `Overwrite` 处理。
- 模式：`Hardlink`、`Symlink`（指向源 canonical 路径）、`Copy`、`Move`；跨文件系统 `EXDEV` 时降级为临时文件（`.omnipilot-tmp-<hex>`）+ `sync_all` + 原子重命名；`TempFileGuard` 保证失败清理。
- 封面下载默认只允许公网 URL（相对路径固定 TMDB 图片域；绝对 URL 拒绝回环/私网/链路本地/ULA/保留地址，并在请求前 `lookup_host` 校验全部解析结果为公网 IP；仅同源重定向；测试夹具需显式开启私网开关）；写 NFO/封面前再次断言目标路径不等于视频文件；NFO 文本节点剥离非法 XML 1.0 控制字符。
- 完成后按需并发刷新活跃媒体服务器（`list_active_limited(64)`），单个服务器失败隔离；发布 `transfer_completed` / `transfer_failed` 事件。
- `rollback_transfer`：仅允许 `completed` 记录；校验目标位于 `target_dir` 内且父链无符号链接；`Move` 原子移回源（源已存在返回 `Conflict`），其余模式删除目标；记录置为 `rolled_back` 并发布 `transfer_rolled_back`。

### 3.3 目录监控 `DirectoryWatcher`

- `notify` `RecommendedWatcher` 回调仅做 `try_send` 到有界通道（256），绝不阻塞；单 dispatcher 去抖表（最多 1024 条 pending，最长 600 秒）+ 大小稳定检查 + 容量 64 的任务队列 + 2 个 worker。
- 去重表（最多 1024 条、10 秒窗口）：同一路径同一大小在窗口内重复稳定通知不再生成新记录，避免 FSEvents 重复 Modify 造成重复转移/跳过记录。
- `start/reload/shutdown`：同一把异步互斥锁串行化 `reload` 与 `shutdown`；`shutdown` 幂等且之后拒绝 `reload`；`reload` 取消并等待旧一代退出（默认 5 秒有界超时，超时显式 `abort()`），并把尚在去抖表/任务队列中未处理的路径迁移给新 generation；worker 外层 `select!` 响应取消；`Drop` 取消并释放 watcher。
- 0 字节文件在首次到期检查时直接丢弃 pending（等待后续真实数据写入触发新 Modify 事件），不会每 50ms 重插占满 1024 槽位；事件分发显式跳过落在任一活跃 `target_dir` 子树下的路径。
- 创建/更新监控目录时校验 `source_dir` 与 `target_dir` 不得相同或互为父子（词法规范化 + 已存在部分 canonicalize）；活跃规则之间 `source_dir` 也不得重叠（`BEGIN IMMEDIATE` 原子校验，冲突返回 `Conflict/409`）；`reload` 再次防御性校验并跳过重叠目录。
- watcher 的路径规范化、notify watcher 初始化与 `scan_directory` 根解析均放入 `spawn_blocking`；服务端 `max_blocking_threads` 提升到 16（Argon2 并发 2 + recognize 4 + transfer 2 之外保留 8 条余量），`hash/verify` 外层增加 30 秒防御性总超时。
- `scan_directory`：不跟随符号链接、深度上限 16、单次最多 2000 个条目，返回 `{watch_directory_id, scanned, completed, skipped, failed, truncated}`。

### 3.4 订阅 `SubscriptionService` 与 `SubscriptionScheduler`

- 权限：普通用户仅可见/可改自己的订阅（`owner_filter`），超管全量；`update/delete` 使用 `id + user_id` 原子条件，越权返回 `NotFound`。
- 检查流程（`CheckGuard` 有界重入守卫，单订阅并发检查返回 `Conflict`）：
  1. 活跃媒体服务器判存（离线/失败降级继续）；电影命中即置 `completed`、`message="library_present"`、不推种；TV 仅当这一季集数齐全时命中并置 `completed`，只命中部分集数不会完结。
  2. 搜索：优先按 `media_source/media_id` 的媒体搜索，失败或为空回退标题搜索；支持限定站点。
  3. 候选过滤与评分：画质/分辨率过滤（`4k/uhd/2160` 等别名）、TV 季号匹配、集数解析（单集或整季包）、跳过已下载集；按 `(score, seeders, size)` 选优。
  4. 以订阅所有者身份调用 `DownloadService::submit_download`；成功后合并 `downloaded_episodes`、更新检查时间与下次检查时间；电影推种即 `completed`，TV 覆盖 `1..=total_episodes`（正偏移时从偏移+1 起）即 `completed`，总集数未知时只有整季包提交成功才完结；失败写 `last_error` 保持 `active`。
  5. 发布 `subscription_checked` 事件。
- 已完成订阅再次检查返回 `checked=false, message="already_completed"`，不搜索、不推种；暂停订阅检查返回 `Conflict`；`pause` 幂等，`resume` 置 `active` 并立即可调度。
- `SubscriptionScheduler`：单循环 `interval` + `list_due(now, batch)` + `FuturesUnordered` + `Semaphore(concurrency)`；默认 60 秒 tick、批量 16、并发 2；`shutdown().await` 在 5 秒有界超时内等待循环退出（超时显式 `abort()` 并 `warn`），`is_shutdown` 可观测；`Clone` 仅增 `Arc<SchedulerInner>` 引用计数，`Drop` 只在 `SchedulerInner` 上取消共享 token。
- 检查写回为 CAS（`WHERE id=? AND user_id=? AND status='active' AND updated_at=?`），并发 pause/PATCH/delete 不会被覆盖；提交前重新查询确认仍为 active；`resume` 拒绝复活 `completed`（409）；目标下载器必须 `is_active=true`；`list_due` 关联 `users.is_active=1`，停用用户的订阅不占用调度批次，运行期遇到停用所有者也会推进 `next_check_at`。
- `total_episodes` 与 `downloaded_episodes` 上限统一为 1000；提交前先校验合并集数不超限；`total_episodes=None` 的 TV 整季包成功提交后直接置为 `completed`，避免每次检查重复推种。

## 4. 服务端（`omni-server`）

- 路由：
  - `/api/v1/media-servers`（GET 超管分页/普通用户活跃选项，POST 201）、`/{id}`（GET/PATCH/DELETE 204）、`/{id}/test`（200 + `{ok,kind,server_name,version,elapsed_ms,message}`）、`/{id}/refresh`（成功 204，失败 502）。
  - `/api/v1/watchers`（全超管）：GET/POST 201、`/{id}` GET/PATCH/DELETE 204、`/{id}/scan`；创建/更新/删除后立即 `watcher.reload()`。
  - `/api/v1/transfers`：GET 超管全量、普通用户仅自己的记录，支持 `status` 过滤；`POST /transfers/run` 超管单文件转移；`POST /transfers/{id}/rollback` 超管回滚。
  - `/api/v1/subscriptions`：GET（`status`/`media_type` 过滤）、POST 201、`/{id}` GET/PATCH/DELETE 204、`/{id}/pause`、`/{id}/resume`（204）、`/{id}/check`（200 返回检查结果）。
- 所有请求体拒绝未知字段；校验规则与存储层一致（路径、模板、间隔、集数、站点 ID 等）；错误统一映射为 `400/404/409/422/502`。
- `init_state` 构造新仓储与服务、启动订阅调度器并首次 `watcher.reload()`；`serve` 在 Axum 优雅停机后依次关闭调度器、watcher 与数据库。

## 5. 测试与门禁

- 新增测试（63 个，含 Fix Round 1 回归 22 个 + Fix Round 2 回归 8 个 + Fix Round 3 回归 2 个 + Fix Round 4 回归 1 个）：
  - `omni-storage` `tests/phase5.rs`（9）：迁移、密钥加密与篡改 fail-closed、PATCH 语义、监控目录校验、订阅唯一冲突与 owner 隔离、到期查询、路径重叠/活跃源冲突/模板扩展名、停用所有者调度过滤与集数上限、同秒 PATCH 严格单调 CAS 与 Completed 不可逆终态。
  - `omni-clients` `tests/media_server.rs`（8）：Emby/Jellyfin/Plex 头与端点、判存、4 MiB 限制、Debug/错误脱敏、registry 有界与驱逐、单服务器并发 ≤ 4、前导空白 64 KiB 边界密钥前缀零泄漏；`tests/pinned_proxy.rs`（2）：非 loopback 域名固定到本地 mock，在 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 环境变量存在时仍直连固定 IP（代理命中为 0）；`http.rs` 单测含 VT/NBSP/全角空格 Unicode 空白边界零前缀泄漏。
  - `omni-engine` `nfo.rs` 单元测试（7）：XML 转义 round-trip、剧集 NFO 与本地降级、路径/URL 安全、非法 XML 控制字符剥离、`imdb_id`/`poster_path` 含 C0 控制字符的 `uniqueid`/`thumb` 合法 XML、私网/回环封面字面量与本地域名 SSRF 拒绝；`watcher.rs` 单元测试（1）：全局排除任一活跃 target 子树。
  - `omni-engine` `tests/phase5_transfer.rs`（17）：四种模式与回滚、覆盖策略、模板清洗与缺失变量、路径穿越/符号链接逃逸/临时后缀、TMDB 封面 + NFO + Emby 刷新与离线隔离、watcher 去抖/忽略临时文件/停机/重载/扫描、Drop 取消、`{title}.nfo`/`poster.jpg` 目标拒绝与 CJK 字节预算、默认封面 SSRF 零发包、1024 个 0 字节文件洪峰下真实媒体仍转移、debounce 中 reload 迁移且无重复记录、慢转移期间有界 shutdown、默认无模板长中文/Emoji/组合字符保留 `.mkv`、302 跳转回环零命中、慢封面期间 reload 等待 in-flight 完成且仅 1 条 Completed、空载惰性启动与新增目录后即时启动、首次启动持久化幂等去重（completed/rolled_back 跳过，新文件与大小变化仍转移）。
  - `omni-engine` `tests/phase5_subscribe.rs`（13）：TV 两集订阅闭环与完成态、媒体库已存在跳过、多用户隔离与暂停恢复、调度器到期检查与停机（含 Clone drop 不取消）、搜索期间 pause 不推种、提交期间 pause 不被 CAS 覆盖、超限合并集数不推种不死循环、未知总集数整季包完成后不再推种、停用所有者不饿死调度、停用下载器拒绝、慢检查有界 shutdown、调度器停机宽限期完成 qB add 后 upsert + CAS 写回且二次检查成功。
  - `omni-server` `tests/phase5.rs`（4）：媒体服务器 CRUD/权限/脱敏/连通性、watcher 与 transfer 生命周期/权限（含路径重叠 422、同源活跃规则 409、轮询等待实时记录 Completed 而非仅 total）、订阅 HTTP 闭环/隔离/校验（含 HTTP 请求后调度器持续 tick、completed 不可 pause/resume）、16 个阻塞任务完全占满 Tokio blocking 池时专用线程 Argon2 登录快速完成。
- 全量门禁（macOS arm64）：
  - `cargo fmt --all -- --check`：通过。
  - `cargo clippy --workspace --all-targets -- -D warnings`：通过。
  - `cargo test --workspace`：**652 passed, 0 failed**（基线 589 + 新增 63，其中 Fix Round 1 回归 22、Fix Round 2 回归 8、Fix Round 3 回归 2、Fix Round 4 回归 1）。
  - `cargo build --release -p omni-server && cargo run --release -p omni-server --example rss_benchmark -- --rounds 6 --warmup-rounds 2`：本机多次实测稳态峰值 **29.17–29.70 MB**（最近一次 29.70 MB）、运行期峰值 **30.06–30.31 MB**、稳态首末增长 **112–656 KB**；同环境基线 `f3fbadf` 实测稳态 **29.38 MB** / 运行期 **29.58 MB**（脚本默认 26/29 MB 预算在本机基线上亦 FAIL，本分支未引入 RSS 回归；运行期峰值满足 ≤32 MB，稳态受平台分配器影响仍高于 28 MB；空载 watcher 在 HEAD 已提前返回不创建 notify，本次显式前置并补充行为测试）。

## 6. 设计决策与残余风险

- **watcher 不用「每事件 spawn」**：单 dispatcher 去抖 + 有界队列 + 2 worker 保证内存与任务数有界，FSEvents 洪峰时 `try_send` 丢弃而非阻塞回调。测试发现同一文件会收到多次稳定通知，因此增加 recent 去重表（同路径同大小、10 秒窗口）避免重复记录；不同大小仍会重新入队。
- **列表不解密密钥**：媒体服务器选项查询只投影 `id/name/kind`，避免每次列表都触碰 AEAD；`list_active_limited(64)` 供订阅/转移批量使用。
- **模板双层防护**：变量清洗保证展示安全，段校验保证路径安全；两者都失败即拒绝，不静默丢弃目录层级。
- **回滚只允许 `completed`**：跳过/失败记录没有本次写入的产物，不允许回滚；`Move` 回滚要求源不存在，防止覆盖回滚后新产生的源文件。
- **订阅更新的 owner 条件写在 SQL**：避免「先读后写」的 TOCTOU 越权；`CheckGuard` 防止同一订阅并发检查重复推种。
- **残余风险**：真实 Emby/Jellyfin/Plex 版本差异（尤其 Plex 搜索回退与 guid 形态）仅通过本地 mock 验证；FSEvents 在监听刚建立瞬间可能漏掉极早创建的文件，生产建议启用后等待数秒或使用主动 `scan`；NFO/封面为 best-effort，TMDB 不可达时仅写本地信息；订阅候选依赖标题解析启发式，冷门命名可能落空并保持 `active` 重试；当前无 Web UI，所有能力通过 REST API 使用。调度器优雅停机在 `shutdown_timeout` 宽限期内等待已进入 `submit_download` 的检查完成 upsert + CAS 写回；若外部下载器调用超过宽限期而被强制 `abort()`，存在下载器侧已推种但本地尚未落盘的短暂窗口，依赖二次检查的原生种子认领/去重防护（Phase 4 C1）避免重复认领，**严禁削弱该原生防护**。


## 7. Fix Round 1（红队独立探针）

针对独立红队 Round 1 的 2 Critical + 12 Major 全部闭环：

- **C1**：`SubscriptionScheduler` 改为 `Arc<SchedulerInner>`，`Drop` 仅在 `SchedulerInner` 上取消/abort；回归覆盖 clone drop 后继续 tick，以及 Axum HTTP 请求（state clone 丢弃）后 50ms 节拍调度器仍实际检查到期订阅。
- **C2**：模板/渲染/执行前强制目标扩展名属于媒体白名单；NFO/封面写入前断言路径不等于目标视频；XML 文本节点剥离非法控制字符；CJK 标题改为 UTF-8 安全 200 字节预算。回归拒绝 `{title}.nfo`、`{title}/poster.jpg`、`{title}`，验证 `poster.jpg.mkv` 标题不覆盖目标视频。
- **M1**：错误摘要先跳过前导空白再取 `64 KiB + max_secret_len` 窗口脱敏后截断；单测 + 500 响应集成测试验证 31/32 字节前缀零泄漏。
- **M2**：封面默认只允许公网；绝对 URL 字面量私网/回环/ULA/链路本地/未指定/保留地址全部拒绝，域名请求前 `lookup_host` 校验全部解析为公网 IP，仅同源重定向；mock 回归验证 127.0.0.1 封面零发包，测试夹具显式开关才允许 loopback。
- **M3**：检查写回改为 `id + user_id + status='active' + updated_at` CAS；提交前重新确认订阅仍 active；`resume` 拒绝 completed（409）；下载器必须启用。回归覆盖搜索期 pause（零推种）、提交期 pause（CAS 不覆盖、最终保持 Paused）。
- **M4**：`MAX_TOTAL_EPISODES=1000` 与 `MAX_DOWNLOADED_EPISODES=1000` 统一；`plan_candidate` 与提交前双重校验合并集数；回归验证超限时不推种、不推进状态、不进入永久 due 循环。
- **M5**：`total_episodes=None` 的 TV 整季包成功提交即置 `completed`；回归验证第二次检查返回 `already_completed` 且 qBittorrent add 次数不再增长。
- **M6/M9**：存储层 `BEGIN IMMEDIATE` 校验 source/target 不重叠、活跃规则 source 不重叠（409），`reload` 防御性校验并跳过重叠目录，事件分发跳过任一活跃 `target_dir` 子树；回归覆盖 `/s → /s/out`、`/s/in → /s`、重复活跃源、停用后可启用。
- **M7**：0 字节文件首次到期即丢弃 pending；回归投放 1024 个空 `.mkv` 后真实媒体仍自动转移。
- **M8**：`reload`/`shutdown` 同锁串行化，`shutdown` 后拒绝 `reload`；pending 与任务队列未处理路径迁移给新 generation；回归验证 debounce 中 reload 不丢文件且仅一条记录。
- **M10**：`list_due` 内连接 `users.is_active=1`；运行期遇到停用所有者推进 `next_check_at`；回归 16 个停用用户到期订阅不饿死活跃用户。
- **M11**：`max_blocking_threads(16)`；watcher 路径解析/watcher 初始化/scan 根解析迁入 `spawn_blocking`；Argon2 hash/verify 外层 30 秒总超时；回归在 16 线程 current_thread 夹具下占满 8 条阻塞线程后登录快速完成。
- **M12**：watcher Generation 与调度器 shutdown 均支持有界超时（默认 5 秒、测试可配 200ms），超时显式 `abort()` + `warn`；回归验证慢抓取/慢检查期间 shutdown 在 1 秒内返回。


## 8. Fix Round 2（红队独立探针）

针对红队 Round 2 的 8 项动态 Major、2 项静态 Major、1 处测试竞态与 2 项小修全部闭环：

- **R2-1**：`truncate_for_message` 在切窗口前按 UTF-8 字符零分配跳过全部 Unicode 空白（VT/NBSP/全角空格），后续仅 `trim_end`；补充 3 组 64 KiB 边缘零前缀泄漏单测。
- **R2-2/R2-3**：`update`/`pause`/`resume`/`update_check_state` 均在 `BEGIN IMMEDIATE` 内令 `updated_at = max(now, existing+1)` 严格单调；`Completed` 不可逆，pause/resume/PATCH 改状态统一 409；回归同秒 PATCH 后旧 CAS 必失败、completed pause/resume/PATCH 均 Conflict。
- **R2-4**：默认无模板分支先拆 stem 与 `.{ext}`，仅清洗/截断 stem（预算 200 - ext - 1）再拼回扩展名；回归 70 中文字符、Emoji、组合字符 `.mkv` 均成功转移且段长 ≤255 字节。
- **R2-5**：存储层活跃规则创建/更新校验新 source/target 与其他活跃规则 source/target 的双向重叠（409）；`match_dir` 先全局排除任一活跃 target 子树；回归链式 A→B、反向回环、跨规则 target 子树均拒绝/不匹配。
- **R2-6**：dispatcher 在 `metadata().await` 后与 `try_send` 前检查取消并回放 pending；`Generation::shutdown` 先等 dispatcher 退出、关闭 job 发送端，再等 workers；worker 不再用 `select!` 半途取消 `transfer_file`，仅停机拉取新任务，未开始任务回流，超时才 abort；回归慢封面期间 reload 原转移正常 Completed、仅 1 条记录、artwork 落盘且 shutdown 有界。
- **R2-7**：Argon2 hash/verify 拿许可后启动 `omni-argon2` 专用 OS 线程 + oneshot（permit 移入闭包），空闲 0 线程；初始化 dummy hash 同样隔离；回归 16 个阻塞任务填满 Tokio blocking 池时登录快速完成。
- **R2-8**：`run_check` 接收可选取消令牌，进入 `submit_download` 前检查取消并零副作用早退；scheduler 不再 `select!` 丢弃检查任务，停机时排空任务等待 upsert + CAS 写回，超时才 abort；回归 qB add 暂停期间 shutdown 仍落盘 download_tasks、推进 downloaded_episodes，二次检查成功选 E02。
- **R2-S1/S5/S4**：封面 DNS 解析 5 秒超时，拿到已验证地址后构造 `resolve_to_addrs` 且 `redirect::Policy::none()` 的临时客户端固定连接并禁止重定向；`uniqueid`/`thumb` 全部经 `sanitize_xml_text`；回归 C0 控制字符合法 XML、302 跳转 127.0.0.1 零命中。
- **Flaky**：`watchers_and_transfers_lifecycle_and_permissions` 轮询等待实时记录 `completed` 且无 `pending`（保留手工 `rolled_back` 记录）后再断言目标文件存在；连续 5 次 `--exact` 运行 5/5 通过。
- **空载惰性**：`reload()` 在 `list_active()` 为空时立即返回（不初始化 notify、不拉起任务），新增 `is_running` 测试断言空载 false、新增活跃目录 reload 后 true 并成功转移；RSS 实测见第 5 节（HEAD 原实现已在 notify 创建前返回，本次显式前置并固化行为）。


## 9. Fix Round 3（红队独立探针）

- **R2-6 / Flaky**：`recent` 去重表（1024 条、10 秒窗口）提升为 `DirectoryWatcher` 级 `Arc<Mutex<...>>`，跨 generation 共享、仅 `shutdown()` 清空；dispatcher 派发时写入并在 worker 完成 `transfer_file` 后以完成时刻刷新 `(path, size)`；`reload()` 迁移 pending 时过滤已记录同路径同大小的未过期项（从未开始执行的队列回流任务 `requeued` 不受误过滤）；worker 仍只回放尚未开始的队列任务。慢封面回归延长至超过 debounce、在慢转移期间重复写入同路径并 reload，断言最终仅 1 条 `Completed`、0 条多余 `Skipped`；`watchers_and_transfers_lifecycle_and_permissions` 连续 10 次运行 **10/10 通过**。
- **R2-S1**：`HttpClient::get_bytes_pinned` 显式 `.no_proxy()`，即使宿主存在 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 也直连 `resolve_to_addrs` 固定地址；`tests/pinned_proxy.rs` 通过子进程注入代理环境验证代理命中 0 且请求命中固定 mock。
- **残余风险记录**：已在第 6 节记录调度器宽限期超时强制 `abort()` 的有界停机取舍，明确依赖 Phase 4 C1 原生种子认领/去重防护且不得削弱。


## 10. Fix Round 4（红队独立探针）

- **持久化幂等去重**：`TransferRecordRepo::has_handled_source(watch_directory_id, source_path, file_size)` 走 `ix_transfer_records_source_path` 索引查询 `completed`/`skipped`/`rolled_back`（`failed` 允许重试；大小变化视为新版本）；watcher worker 在执行自动转移前用与落盘一致的 canonical source 路径 + `job.size` 查询，命中则直接跳过、不调用 `transfer_file`、不产生记录，并刷新内存 `recent`；手动 `POST /api/v1/transfers/run` 路径不受影响。
- **回归**：新增 `watcher_first_start_does_not_retransfer_previously_handled_files`，覆盖首次启动空 `recent` 下 `completed` 与 `rolled_back` 同路径事件零新增记录、新文件正常转移、同路径大小变化重新转移；`watchers_and_transfers_lifecycle_and_permissions` 连续 10 次 **10/10 通过**。
