# Phase 4 — 下载器驱动与「搜・刮・下」完整闭环（里程碑 #3）

**分支**：`feat/p4-downloaders`  
**基线**：`cbdfb0b`（Route A 净化后的 `omni-*` main）  
**提交身份**：`tuoro`

本里程碑在纯 `omni-*` Route A 架构上交付：精简双表迁移 + AEAD 下载器凭据仓储、纯 Rust Bencode/InfoHash 解析器、qBittorrent WebUI API v2 与 Transmission JSON-RPC 原生驱动、`DownloadService`（安全拉取 `.torrent`、推送、实时聚合、任务控制与事件）、Route A 下载器/下载任务 API，以及覆盖 P0 端到端闭环与安全边界的测试。

## 1. 数据层（`omni-storage`）

### 1.1 迁移 `0005_downloaders.sql`

严格保持**两张表**，无补丁表、无冗余死列：

- `downloaders`：`id, name, kind('qbittorrent'|'transmission'), base_url, username, password, default_save_path, default_category, default_tags(JSON 数组), is_default, is_active, timeout_secs, created_at, updated_at`。
  - `ux_downloaders_name_nocase ON downloaders(lower(name))`：名称大小写不敏感唯一（仓储同时 trim 校验）。
  - `ux_downloaders_default ON downloaders(is_default) WHERE is_default = 1`：数据库级保证全局最多一个默认下载器；`create/update` 在同一个 `BEGIN IMMEDIATE` 事务内先清除旧默认再写入新默认。
- `download_tasks`：`id, downloader_id, user_id, info_hash, alternate_hash, title, site_id, site_name, media_type, media_source, media_id, season, episodes, save_path, category, tags, size_bytes, status, created_at, updated_at`；外键 `downloader_id → downloaders ON DELETE CASCADE`、`user_id → users ON DELETE CASCADE`、`site_id → sites ON DELETE SET NULL`。
  - `ux_download_tasks_downloader_hash(downloader_id, info_hash)` 唯一键；`idx_download_tasks_alternate_hash(downloader_id, alternate_hash) WHERE alternate_hash IS NOT NULL` 部分唯一索引；`ix_download_tasks_user_created(user_id, created_at DESC)`。
  - `media_type` / `status` 带 CHECK 约束，仅允许英文强类型值。

### 1.2 仓储与 AEAD

- `DownloaderRecord` 自定义 `Debug` 与 `Serialize`：`password` 非空时输出 `"[REDACTED]"`，空/NULL 输出 `null`。
- `DownloaderRepo::create`：先插入 `password = NULL` 取得 `id`，再在**同一事务**内用 `CredentialVault::encrypt_field("downloaders", "password", id, ...)` 回写密文；AAD 精确为 `omnipilot:v1:downloaders:password:{id}`。SQLite 主文件与 WAL 中无明文密码。
- `DownloaderRepo::update(id, patch, clear_throttle_state)`：缺省密码或 `"[REDACTED]"` 保留旧密文；`null` 显式清空；新值重新加密；`clear_throttle_state` 为真时在同一事务内删除限速账本。更新和删除都会驱逐这台下载器的会话缓存。
- 读取时对非空密码强制校验 `enc:v1:` 前缀并按行 AAD 解密，篡改、错密钥、跨行密文挪用全部 fail-closed。
- `DownloadTaskRepo::upsert` / `upsert_owned`：按 `(downloader_id, info_hash)` 幂等；`upsert` 等价于 `upsert_owned(task, false)`。事务内先查既有行：其他用户任务在 `allow_takeover=false` 时**零写入回滚**并返回 `StorageError::Conflict`；同 owner 或 `allow_takeover=true` 才更新内容字段（`created_at` 始终保留，显式接管同时写入 `user_id`）。`DownloadService` 使用 `upsert_owned(&new_task, actor.is_superuser)` 并把存储冲突映射为 `409 download_task_exists`，不再依赖写入后的归属检查。
- `DownloadTaskRepo::update_status` / `update_fields`：更新条件绑定 `(downloader_id, info_hash, user_id, id)`；仅当调用方加载并校验过的任务快照仍指向同一记录时才写入，0 行影响返回 `Ok(None)`，杜绝远端操作在途期间任务被删除重建或接管后的 TOCTOU 改写。
- `credential_migration::validate_all_credentials` 增加 `downloaders.password` 校验；preflight/backfill 路径同样覆盖该列（若出现裸明文则在同一回填事务内加密，常态启动严格 fail-closed）。

## 2. 驱动层（`omni-clients`）

### 2.1 纯 Rust Bencode / InfoHash

- `bencode.rs`：零外部 bencode 依赖，仅复用 workspace `sha1`/`sha2`；无 `unsafe`。
- 严格校验整数（无前导零/`-0`/溢出）、字节串长度、字典键唯一、尾随字节、深度 ≤ 64、总字节 ≤ 4 MiB、`name`/`name.utf-8` UTF-8 与长度、`length` 与 `files` 互斥及总大小溢出。
- 路径与结构加固：`files[*].path`（及可选 `path.utf-8`）必须是非空列表，每段为非空合法 UTF-8；`info["name"]` 与 `info["name.utf-8"]` 同时存在时**两者均独立执行**非空、长度（≤4096 bytes）、合法 UTF-8 与安全组件校验，缺失 `path` 或 `name` 均拒绝。
- Windows 路径安全：`name` 与每段 `path` 拒绝 `.`/`..`、以 `.` 或空格结尾的组件、`/`、`\`、`:`、NUL/控制字符，以及大小写不敏感的 Windows 保留设备名（取首个 `.` 前主干匹配 `CON`/`PRN`/`AUX`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`）。
- `pieces` 必须是字节串且**非空**（空串返回 `torrent pieces must not be empty`），长度必须为 20 的倍数；`meta version` 仅接受缺省/1/2，其余拒绝。
- 提取顶层 `info` 字典**原始字节切片**（不重编码）计算 SHA-1 → 40 位小写十六进制；`meta version == 2` 且无 `pieces` 时计算 SHA-256 → 64 位小写十六进制。
- `parse_magnet_infohash` 支持 `urn:btih:` 40 位 hex、32 位 base32 归一化，以及 `urn:btmh:` 64 位 hex（含 `1220` 前缀）。
- `normalize_info_hash` 统一 API 路径/任务表 hash 为 40/64 位小写 hex。

### 2.2 统一驱动与有界控制状态

- `DownloaderDriver` 枚举统一 qBittorrent / Transmission 的 `test_connection / add_torrent / list_torrents / pause / resume / delete / update`。
- `HttpClient` 新增 `ProviderKind::Downloader`（独立数据源信号量），复用共享 `reqwest` 客户端（rustls、同源/标准升级重定向、4 MiB 流式上限）。
- `DownloaderControlRegistry`（`moka` 硬容量 64；凭据拒绝标记随控制状态保留，不按空闲时间淘汰）按下载器身份（类型 + 规范化地址 + 账号密码）隔离：
  - 单下载器 `Semaphore(4)`；
  - `CircuitBreaker`；
  - 有界会话缓存（qB Cookie / Transmission Session-Id，TTL 30 分钟）。
- 请求顺序固定为：单下载器信号量 → 下载器数据源信号量 → 全局信号量，等待受本次请求超时预算约束。
- 错误脱敏：请求体/URL/请求头值不进入 `Debug`；错误文本精确脱敏密码、Cookie、Basic 认证头、Session-Id 与额外 secrets；响应头仅保留 `set-cookie` / `x-transmission-session-id` / `content-type` 且限量截断。

### 2.3 qBittorrent WebUI API v2

- `POST /api/v2/auth/login` 表单登录，缓存 `SID`（兼容 `QBT_SID*` 命名）；登录与 401/403 重登由按下载器身份隔离的异步互斥锁 single-flight 串行化：并发冷启动只登录一次，并发 403 仅首个请求真正重登，其余请求复用已刷新的 `SID` 后重试；每个请求**最多重试 1 次**。
- `GET /api/v2/app/version`（测试连接）、`GET /api/v2/torrents/info`（归一化状态/速度/进度/ETA/大小/路径/分类/标签）。
- `POST /api/v2/torrents/add`：磁力链走表单 `urls`；`.torrent` 走纯 Rust 构造的 `multipart/form-data`（`torrents` 原始字节 + `savepath/category/tags/paused/ratioLimit/seedingTimeLimit/dlLimit/upLimit`）。
- **提交前预查（G1）**：解析出 `expected_hash`（magnet 提取全部合法 `xt` 候选；hybrid `.torrent` 同时暴露 v1 与完整 v2 hash）后先 `GET /api/v2/torrents/info?hashes=<hash>`（hash 经规范校验并用表单编码构造 query）；命中（大小写不敏感；`hash`/`infohash_v1` 仅精确，仅 `infohash_v2` 允许 40 位截断前缀）立即返回 `duplicate: true` 与既有任务 `info_hash/name`，**不调用 `POST /torrents/add`**，避免真实 qBittorrent 对重复种子返回 `200 Ok.`（不暴露 duplicate 信号；旧版可能返回 `Fails.`）绕过认领防护或修改既有 tracker/tag；首查为空时用其余 `xt` 与 64 位截断 40 位前缀回退预查，仍未命中后无条件用字段感知谓词扫描未过滤列表的 `infohash_v1/v2`（覆盖纯 btih 与混合 btih+btmh，保证与 accepted 后扫描完全对称）；查询为空才执行 add，并保留原失败/`Fails.` 后按列表兜底判重。accepted add 后再从未过滤列表解析 qB 实际 TorrentID（hybrid/v2-only 为截断 v2 40 位）作为 outcome 的规范 `info_hash`，保证首次任务键与后续 duplicate/list/pause/delete 一致；引擎在调用下载器前对全部候选 hash（magnet 全部 `xt`、hybrid v1/v2、64 位及其 40 位截断前缀）做本地归属预检查，防止远端条目缺失时先 POST 再 409 的副作用。
- **Fix Round 4 边界闭环**：磁力链入口新增 `parse_magnet_infohashes_checked`，按 BEP-9/BEP-52 限制最多 1 个去重后的 `btih`（40 位）与 1 个去重后的 `btmh`（64 位），出现两个及以上不同同类 hash 时返回 422 `InvalidInput`（`"磁力链包含多个冲突的 info hash"`）；`DownloaderAddOutcome` 透传 qBittorrent 远端 `info_hash_v1`/`info_hash_v2`；引擎严格按 `canonical_hash` 查询 `canonical_existing`，仅当远端元数据同时背书 `previous_hash` 与 `canonical_hash` 时迁移旧任务（`info_hash_v1` 仅精确匹配，`info_hash_v2` 精确或 40 位前缀匹配），未获可信证明且 `duplicate` 的普通用户直接 409 `torrent_already_exists`；任务迁移以 `alternate_hash` 持久化旧 v1 别名并参与预检/控制/upsert。
- **Fix Round 3 边界闭环**：预查/回查统一改为 `serde::de::Visitor` 流式扫描完整 `/torrents/info` 响应，逐元素仅反序列化 `hash/infohash_v1/infohash_v2/name` 四个轻量字段，命中后以 `IgnoredAny` 跳过剩余元素，内存 O(1) 于种子数量且不受 `MAX_DOWNLOADER_TORRENTS=2000` 展示上限截断；accepted add 后查询与 `Fails.` 兜底查询的错误（含 `ResponseTooLarge`/5xx）不再被吞掉，accepted 分支仅 `Ok(None)` 才回退 `expected_hash`，`Fails.` + `Ok(None)` 返回 `InvalidResponse`。新增 `resolve_torrent_id`（复用 `find_torrent_by_hashes`）：先按 `hashes=<info_hash>` 过滤查询，40 位未命中时用流式未过滤扫描定位当前 TorrentID，64 位未命中时回退 40 位前缀查询；引擎控制操作先解析当前 TorrentID，若与任务键不同则原子迁移 DB 键后下发并写回。
- 控制：`pause`（404 回退 v5 `/stop`）、`resume`（404 回退 `/start`）、`delete`（`deleteFiles`）、`setDownloadLimit`、`setUploadLimit`、`setCategory`、`addTags`、`setShareLimits`、`setLocation`。

### 2.4 Transmission JSON-RPC

- `POST /transmission/rpc` + HTTP Basic Auth；409 读取 `X-Transmission-Session-Id` 存入有界会话并自动重试一次；持续 409 不再循环。
- `session-get`、`torrent-add`（`filename` 磁力链 / base64 `metainfo` `.torrent` 字节，精确区分 `torrent-added` 与 `torrent-duplicate`）、`torrent-get`、`torrent-start/stop/remove`（`delete-local-data`）、`torrent-set`（限速/标签/分享率）、`torrent-set-location`。
- 控制操作先用定向 `torrent-get(ids: [规范 hash])` 校验存在，再以 `ids: [规范 hash]` 下发标准 RPC（Transmission 3.00/4.1.5 均支持 SHA-1 `hashString` 作为 `ids`）；单种详情直接定向查询，不再回退全量列表；`torrent-set` 失败时仅对可重试错误当场重试一次，仍失败直接返回错误，绝不回滚已添加的种子。
- 限速单位：API 统一 bytes/s，Transmission RPC 使用 kB/s（1 kB/s = 1000 bytes/s），**最小粒度为 `1 kB/s`（1000 bytes/s）**；非零亚 kB 值向下取整（至少 1 kB/s，0 表示关闭限速），读取时乘 1000 还原；`*Limited=true` 且限速值为 0 表示该方向禁止传输（已停传），映射为 `download_limit_blocked`/`upload_limit_blocked` 而非不限速；`torrent-duplicate` 分支不执行 `torrent-set`，避免修改既有任务限速。
- 说明：Transmission 无分类概念，`category` 在 Transmission 路径忽略；`seeding_time_limit` 在提交与更新时显式拒绝（REST 422，客户端返回 `ClientError::Config`），不再静默忽略；qBittorrent 的标签更新按集合替换（对比远端当前标签算差集调用 `addTags`/`removeTags`）。

### 2.5 `.torrent` 安全拉取

- `DownloadService` 对 `http(s)` 种子链接统一由服务端拉取：`SiteRepo` 取已解密站点记录，`resolve_site_url` 强制同源/标准升级，`HttpClient::site_get` 注入 `cookie/ua/apikey/token` 并受 4 MiB 流式上限与站点流控约束；Bencode 校验通过后把原始字节推给下载器（私有 PT 站点不依赖下载器自身 Cookie/IP）。
- 普通用户提交 `http(s)` 必须携带 `site_id`，且站点必须存在并 `is_active == true`；与站点不同源直接拒绝（SSRF 防线）。未携带 `site_id` 的裸 `http(s)` 仅允许 `Superuser`。
- 磁力链不发起服务端抓取，直接解析 `info_hash` 并推送；入口拒绝多个不同 `btih`/`btmh` 的冲突磁力链（422）。

## 3. 服务层（`omni-engine`）

`DownloadService` 挂入 `AppState`，覆盖：

- `submit_download`：支持 `enclosure`（magnet/http(s)）或 `torrent_cache`（按缓存 hash 精确取回，走同一站点安全拉取路径；指定 `site_id` 时校验其域名与缓存项 `domain` 一致，不一致返回 422）；缺省下载器取 `is_default && is_active`。采纳下载器返回的规范 info hash（`outcome.info_hash`，缺省回退本地 hash）作为任务键并用于本地归属/查重；`canonical_existing` 始终严格按 `canonical_hash` 通过 `get_by_key_or_alias` 查询，严禁复用来自其他候选 `xt` 的 `existing`；仅当存在可信同种证明（远端 `info_hash_v1`/`info_hash_v2` 同时背书 `previous_hash` 与 `canonical_hash`；`info_hash_v1` 仅精确相等，`info_hash_v2` 允许精确或 40 位截断前缀）时才允许把旧任务 `prev` 迁移到 canonical；未获可信证明且 `outcome.duplicate` 的普通用户直接返回 `409 torrent_already_exists`，不迁移、不建行；普通用户若下载器返回 `duplicate` 且本地无对应记录，返回 `409 torrent_already_exists` 且不写任务行，仅 Superuser 可显式收养未入库远端任务；可信迁移通过 `DownloadTaskRepo::migrate_info_hash` 原子迁移旧键到 canonical 并把旧键存入 `alternate_hash`（保留 `id`/`created_at`、目标键在 `info_hash`/`alternate_hash` 被占返回 409 `download_task_exists`），再通过 key-or-alias upsert；普通用户跨 owner 仍 409。成功（含合法 duplicate）后原子 upsert 并发布 `OmniEvent::DownloadAdded`。
- `list_live_downloads`：`FuturesUnordered` 并发查询活跃下载器（最多 64 台），每台独立超时（`timeout_secs + 2s`）隔离；失败写入 `warnings` 不拖垮健康下载器；按 `(downloader_id, info_hash)` 精确匹配 canonical，随后回退匹配 `torrent.info_hash_v1`（仅精确）与 `torrent.info_hash_v2`（精确或 40 位截断前缀）合并任务元信息；检测到 `torrent.info_hash` 与任务键不同时尽力原子迁移：成功保留归属，`Conflict` 或记录消失时 `tracing::warn!` 并隐藏旧任务归属（不把冲突的旧任务冒充渲染为新 hash），其他存储错误记录 `tracing::warn!`；普通用户仅见本人任务；硬上限：每下载器最多 2000 条、合并最多 10000 条。
- `pause_task` / `resume_task` / `update_task` / `delete_task`：仅超级管理员或任务所属 `user_id` 可操作；同步更新任务状态/字段；删除调用下载器（`NotFound` 幂等）后标记 `deleted`；发布 `DownloadUpdated` / `DownloadDeleted` 事件。四个控制操作均把加载时校验过的任务快照 `(task.id, task.user_id)` 传入仓储更新条件；控制操作加载任务时使用 `get_by_key_or_alias`，使旧 v1 别名仍可命中已迁移的 v2 行；控制前通过 `DownloaderDriver::resolve_info_hash` 解析远端当前 TorrentID（qB 先过滤查询，40 位未命中再流式未过滤扫描，64 位回退 40 位前缀查询），检测到迁移时先原子迁移任务键（保留旧别名），再用当前 TorrentID 下发控制并写回状态/字段/事件；若远端操作在途期间任务被删除重建或被接管导致 0 行影响，直接返回 `404` 且不发布成功事件。
- `test_downloader`：返回 `{ok, kind, version, elapsed_ms, message}`，失败也返回结构化安全消息。
- `omni-core::OmniEvent` 仅新增真实发射的 `DownloadAdded`、`DownloadUpdated`、`DownloadDeleted`。

## 4. API 层（`omni-server`）

全部 Route A：无 `ApiResponse` 信封；`200`/`201`/`204`；错误 `{code,message,details?}`；请求 DTO `deny_unknown_fields`；无参路由挂 `EmptyQuery`；分页 1-based `{items,total,page,page_size}`。

### 4.1 下载器 `/api/v1/downloaders`

- `GET /downloaders`：超管返回脱敏完整记录分页；普通用户返回启用选项 `{id,name,kind,is_default}` 分页。
- `POST /downloaders`（超管，201）；`GET /downloaders/{id}`（超管，EmptyQuery）；`PATCH /downloaders/{id}`（超管，缺省/`[REDACTED]` 保留密码、`null` 清空、任意更新驱逐会话缓存）；`DELETE /downloaders/{id}`（超管，204，驱逐缓存）；`POST /downloaders/{id}/test`（超管，EmptyQuery）。

### 4.2 下载任务 `/api/v1/downloads`

- `GET /downloads`（AuthUser，可选 `downloader_id`/`status` 过滤，1-based 分页 + `warnings`）。
- `GET /downloads/history`（AuthUser，持久化任务历史分页；普通用户仅本人）。
- `POST /downloads`（AuthUser，201 + 任务详情、`info_hash` 与 `duplicate`）。
- `POST /downloads/{downloader_id}/{hash}/pause|resume`（超管或任务所有者，EmptyQuery，204）。
- `PATCH /downloads/{downloader_id}/{hash}`（超管或任务所有者，EmptyQuery，200）。
- `DELETE /downloads/{downloader_id}/{hash}`（超管或任务所有者，可选 `delete_files=false`，204）。

## 5. 验收门禁实测

| Gate | 命令 | 结果 |
|---|---|---|
| 格式 | `cargo fmt --all -- --check` | ✅ 零差异 |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` | ✅ 零警告 |
| 测试 | `cargo test --workspace` | ✅ **28 个测试二进制 + 6 个 doc-test 段（共 34 个 test result 段） / 557 passed / 0 failed** |

Phase 4 新增覆盖：

- `omni-clients` lib：Bencode/InfoHash 23 项（单文件/多文件精确 SHA-1 向量、v2 SHA-256、畸形/深度/超限拒绝、magnet hex/base32/btmh、冲突多 `btih`/`btmh` 拒绝、双 name 校验、Windows 路径/保留设备名、空 pieces）；驱动单测 8 项（qB/Transmission 映射、qB hash 精确/大小写/40-64 位前缀匹配、会话 TTL、控制注册表上限与 Debug 脱敏）。
  - `omni-clients/tests/downloaders.rs` 16 项：Mock qBittorrent 全链路（SID 缓存、403 单次重登、并发冷启动/并发 403 single-flight、multipart 上传原始字节、magnet 添加、重复幂等、列表/暂停/恢复/限速/分类/标签/路径/删除、密码与 SID 零泄露、v5 `/stop`/`/start` 回退）；新增 qB 预查回归（Mock 对 POST add 永远返回 `200 Ok.`、远端已有原生种子时返回 duplicate、校验仅发起 `/torrents/info?hashes=` 且未发起 POST add；覆盖 40 位精确查询、64 位 v2-only 首查为空后回退 40 位截断前缀、多 `xt` hybrid 候选逐个/合并查询、hybrid `.torrent` 经 v2 哈希命中、仅 btih 的 hybrid magnet 经未过滤列表 `infohash_v1` 命中、accepted add 以 qB TorrentID（截断 v2 40 位）为 canonical、btih-only hybrid 在 metadata 到达前暂存 v1 而迁移后预查返回当前 TorrentID、2005 条列表中位于第 2000 条之后的 hybrid 目标仍被流式预查命中且零 POST add、accepted add 后列表 500 错误向上传播而不回退 expected_hash、多 btih 冲突磁力链在发起任何 qB 请求前拒绝）；Mock Transmission 全链路（409 握手单次重试、Basic Auth 脱敏、base64 `metainfo` 与 magnet、`torrent-duplicate` 不改既有任务限速、kB/s↔bytes/s（1000 进制）往返、列表/控制/删除、持续 409 不循环）。
- `omni-storage/tests/downloaders.rs` 17 项：0005 迁移表/列/索引/版本（含 `alternate_hash` 列与部分唯一索引）；密码密文落库与 DB+WAL 零明文扫描；正确 AAD 解密、篡改/错密钥/跨行 AAD 挪用 fail-closed；`[REDACTED]`/缺省保留、`null` 清空；`is_default` 原子单选；名称大小写冲突；base_url 拒绝 userinfo/query/fragment/控制字符/ftp；任务 upsert 幂等保留首 owner/created_at、异 owner 零写入冲突、显式接管、并发提交仅一成功且不覆盖胜者元数据；用户过滤分页；downloader/user 级联删除、site SET NULL；凭据迁移全库校验与回填后明文 fail-closed；`update_status`/`update_fields` 错误 owner/id 及删建后旧快照零影响；`migrate_info_hash` 保留 id/created_at、将旧 hash 写入 `alternate_hash`、释放旧 info_hash 键但保持别名可查、`old_hash == new_hash` 返回 `InvalidData`、错误 owner/id 零写入、目标键被其他任务在 `info_hash` 或 `alternate_hash` 占用返回 `Conflict`、幂等重试与 key-or-alias upsert 不产生双行。
- `omni-server/tests/phase4_downloaders.rs` 21 项：
  1. 下载器 CRUD、脱敏、校验（含 `base_url` 控制字符 422 `validation_error`）、默认唯一、会话驱逐、角色边界；
  2. **P0 端到端闭环**：Mock TMDB + Mock PT 站点（加密 Cookie）+ Mock qBittorrent & Transmission：登录 → 建站点与下载器 → 搜索媒体并评分排序 → 选最高分种子 → 带站点 Cookie 拉 `.torrent` 算 infohash → 推送下载 → 实时进度合并 → 暂停/恢复/更新/删除 → 历史与事件；并覆盖 `torrent_cache` 与 `site_id` 域名不一致 422；
  3. 安全与隔离：普通用户跨源 SSRF 被拒且内网零命中、停用站点被拒、裸 HTTP 仅超管、他人任务不可见/不可操作/重复提交 409、离线下载器进入 warnings 且不阻塞健康下载器；
  4. qBittorrent 远端已有任务：普通用户 duplicate 提交 409 `torrent_already_exists`、无任务行、pause/PATCH/delete 404、远端元数据未变；超管可显式收养；
  5. Transmission 远端已有任务：普通用户 409 且远端限速/标签/路径不变，超管收养亦不触发 `torrent-set`；
  6. Alice/Bob 并发提交同 hash：一个 201 一个 409，胜者 title/save_path/category/tags/status/user_id 与远端元数据未被覆盖；
  7. 引擎采纳下载器返回的规范 hash：btmh 64 位 magnet → 201 返回 40 位规范 hash，历史/实时合并/暂停/删除均按规范 hash 命中，其他用户按规范 hash 查重 409；
  8. G1：Mock qBittorrent 对重复 POST add 返回 `200 Ok.` 且远端存在原生种子时，普通用户提交返回 409 `torrent_already_exists`、DB 无任务行、未发起 POST add、远端元数据未变；超管收养同样走预查；
  9. N1：Alice 的 `pause` 远端请求在途时硬删除其任务并由 Bob 同 key 重建，Alice 的 pause 返回 404，Bob 任务行仍为 queued 且 title/save_path/category/tags/user_id 完整未被覆盖；
  10. qB 5.x v2-only canonical 一致性：Mock 将 POST add 的 64 位 v2 hash 存为截断 40 位 TorrentID，首次提交返回 40 位并写入任务/实时合并，重复提交预查命中同一 40 位且不再次 POST add、历史仍仅 1 行，pause/delete 用 40 位成功；
  11. 远端缺失时跨用户预检查：Bob 的 v2-only 任务远端条目被外部删除后，Alice 提交同一 btmh magnet（带攻击者路径/标签）在 POST add 前即被引擎按候选别名键（64 位及其 40 位截断）判定 `409 download_task_exists`，qB 未新增任何条目、Bob 任务元数据保持完整；
  12. Round 3 btih-only hybrid 重提交迁移：metadata 到达后 qB TorrentID 由 v1 变为截断 v2，A 重提交同一 btih-only magnet 幂等成功且仅 1 行、保留 `id`/`created_at`、旧 v1 键释放；B 提交 btih 或 btmh 均 409 `download_task_exists` 且零新增 POST add；
  13. Round 3 btih-only hybrid 实时列表别名匹配：metadata 到达后 A 的实时列表按 `infohash_v1` 回退匹配旧 v1 任务并尽力迁移 DB 键，A 可见且归属正确，超管列表仅 1 条、归属 A、无重复/无主条目；
  14. Round 3 btih-only hybrid 控制解析：metadata 到达后 A 以旧 v1 键 pause，引擎解析当前截断 v2 TorrentID、原子迁移 DB 键并以当前 ID 下发，远端状态 pausedDL、历史 1 行 status=paused；随后用截断 v2 键 resume/delete 均成功且状态写回正确；
  15. Round 3 2005 条流式预查服务端闭环：qB 返回 2005 条（hybrid 目标位于索引 2000、`hashes=` 仅匹配截断 v2 hash、POST add 永远 `200 Ok.`），普通用户提交 btih-only magnet 仍命中预查返回 409 `torrent_already_exists`、零 POST add、远端 2005 条不变、DB 无任务行；
  16. Round 4 multi-btih 走私拒绝：Alice 拥有 H2、远端存在原生 H1，提交 `xt=btih:H1&xt=btih:H2` 与反向顺序均 422 `validation_error`（details 含 `磁力链包含多个冲突的 info hash`）、零新增 POST add、DB 无 H1 行；
  17. Round 4 伪造 `btih+btmh` 认领拒绝：Alice 拥有 64 位 v2 任务 H2_v2、远端原生 H1 仅 `infohash_v1=H1`（无 `infohash_v2=H2_v2`），两种参数顺序提交均 409 `torrent_already_exists`、零新增 POST add、DB 无 H1 行、Alice 任务逐字段不变；
  18. Round 4 远端删种后别名防冲突：btih-only hybrid 迁移到截断 v2 且 `alternate_hash=v1` 后清空远端 torrent，Bob 再提交旧 v1 仍 409 `download_task_exists` 且零 POST add/零双行；Alice 用旧 v1 pause 仍命中自己的 v2 行并写回 paused；
  19. Round 4 实时列表迁移冲突：目标 v2 被 Bob 任务的 `alternate_hash` 占用时，超管列表仅显示 1 条且 `user_id`/`task_id` 为 null（不把 Alice 旧任务冒充为新 hash 归属），Alice 列表 total=0，双方 DB 行均未被改写；
  20. Round 5 前缀伪造 `btmh` 认领拒绝：远端原生 H1 仅 `infohash_v1=H1`（无 `infohash_v2`），Alice 先提交 `btmh=H2=H1+"b"*24` 获得 H2 任务行并清空远端 H2；随后两种顺序提交 `btih:H1+btmh:H2` 均 409 `torrent_already_exists`、零新增 POST add、DB 无 H1 行、Alice H2 行逐字段不变；Alice/超管 live 不把 H2 归属到 H1，Alice 用 H2 pause 不迁移任务键且远端 H1 状态不变；
  21. Round 6 混合 `btih+btmh` 预查对称拦截：远端原生 hybrid 为 `hash=P（截断 v2）、infohash_v1=H1、infohash_v2=V2`，Alice 无本地任务，两种顺序提交 `btih:H1+btmh:H2`（H2 为任意 64 位）均 409 `torrent_already_exists`、POST add 调用次数为 0、DB 无 P/H1/H2 行、远端原生 hybrid 任务逐字段未变。

## 6. 稳态 RSS 压测（release）

脚本 `scripts/rss_benchmark.py` 新增有状态 Mock 下载器（qBittorrent v2 + Transmission JSON-RPC）与每轮下载器回合：推送 4 个任务（qB/TR 混合）、实时进度查询、暂停/恢复/限速/标签/路径更新、删除并校验清空。预算门禁更新为稳态 ≤ 26 MB、恶意轮峰值 ≤ 29 MB、增长 < 2 MB。

实测（`--rounds 6 --warmup-rounds 2`，采样间隔 15 ms）：

- 稳态各轮结束 RSS：`25072, 25088, 25088, 25296, 25712, 25712 KB`
- 稳态峰值：**25712 KB（25.11 MB）≤ 26 MB**
- 增长（round1→last）：**640 KB < 2 MB**
- 恶意轮结束 RSS：**26272 KB（25.66 MB）**
- 运行时峰值（含恶意轮）：**26272 KB（25.66 MB）≤ 29 MB**
- 结果：`PASS: steady and peak RSS within budget`

## 7. 红队修复记录（2 Critical + 4 Major + 5 Minor）

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| C1 | 普通用户不能借 `duplicate=true` 认领远端既有任务：仅 Superuser 可显式收养未入库远端任务，否则 409 `torrent_already_exists` 且不 upsert；Transmission `torrent-duplicate` 分支不再调用 `torrent-set` | qB/Transmission 远端既有任务 409、无任务行、控制接口 404、远端限速/标签/路径不变；超管收养成功 |
| C2 | 新增 `StorageError::Conflict` 与 `DownloadTaskRepo::upsert_owned`：`BEGIN IMMEDIATE` 内先查归属，异 owner 且未允许接管时零写入回滚；引擎改用原子 upsert 并映射 409 `download_task_exists` | 存储层 Alice/Bob 并发 upsert 一胜一冲突且胜者字段完整；服务端并发同 hash 提交一 201 一 409，历史/实时/远端字段均未被覆盖 |
| M1 | Transmission 限速 API bytes/s 与 RPC kB/s 双向换算（写入向下取整至少 1 kB/s，读取乘 1000） | 1_048_576 bytes/s ↔ 1048 kB/s 覆盖 add/update/list，1 byte/s → 1 kB/s；重复添加不改限速 |
| M2 | 引擎采纳下载器返回的规范 `info_hash`（缺省回退本地 hash），本地查重/任务键/事件/响应/实时合并统一使用规范 hash | btmh 64 位 magnet 经 Mock Transmission 返回 40 位规范 hash：201 返回规范 hash、历史与实时合并命中、pause/delete 成功、其他用户按规范 hash 409 |
| M3 | `validate_base_url` 在 `Url::parse` 前拒绝任意控制字符；下载器/下载错误映射补充 `StorageError::InvalidData` → 422 `validation_error` | `POST /api/v1/downloaders` 携带换行 `base_url` 返回 422 且 `code=="validation_error"` |
| M4 + m1 | Bencode 解析加固：`files[*].path` 非空合法 UTF-8 列表且拒绝 `.`/`..`、分隔符、NUL/控制字符，缺失 `path` 拒绝；`name` 同样校验；`pieces` 必须为字节串且长度为 20 的倍数；`meta version` 仅允许缺省/1/2 | `["..","evil"]`、`name="../evil"`、缺失 path、v2 `pieces=i0e`、非字节 pieces、v1 pieces 长度非 20 倍数、未知 meta version 全部拒绝 |
| m2 | qBittorrent 登录按 `downloader_id` 异步 single-flight：并发冷启动只登录一次；并发 401/403 仅首个真正重登，其余复用刷新后的 `SID` 重试 | 4 并发冷启动 `login_count==1`；轮换 SID 后 4 并发请求仅新增 1 次登录且全部成功 |
| m4 | `torrent_cache` 指定 `site_id` 时校验站点域名与缓存项 `domain` 一致，不一致返回 422 | P0 E2E 中另一启用站点提交缓存 hash 返回 422 且不产生任务 |
| m5 | `pause_task`/`resume_task` 检查 `update_status` 返回值，任务并发删除返回 404 且不发布 `DownloadUpdated` | 代码路径保证；删除/状态更新沿用既有回归 |
| m7 | 里程碑文档去除提交身份邮箱字面量，并同步修复记录、最终测试数与 RSS 数据 | 本文件 |

说明：按 C2 契约，Superuser 重复提交其他用户已有任务会显式接管并更新 `user_id`（`created_at` 保留）；普通用户仍受归属冲突保护。

## 8. Fix Round 2 修复记录（G1 / N1 / N2+G2+N4 / N5）

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| G1 | `QBittorrentClient::add_torrent` 在解析出候选 hash 后、POST add 前先 `GET /api/v2/torrents/info?hashes=<hash>` 精确预查；命中即返回 `duplicate: true` 与既有任务信息，不发起 POST add；解析 magnet 全部合法 `xt` 候选、hybrid `.torrent` 同时带 v1+完整 v2 hash；首查为空时用其余候选与 64 位截断 40 位前缀回退预查，仅 btih 候选再查未过滤列表 `infohash_v1/v2`；accepted add 后从未过滤列表解析 qB 实际 TorrentID 作为 canonical `info_hash`；保留 POST 失败/`Fails.` 后列表兜底；引擎在驱动前按全部候选别名键做本地归属预检查 | 客户端 Mock：`POST /torrents/add` 永远 `200 Ok.` + 远端已有种子 → duplicate 且零 POST add、远端元数据未变；覆盖 40 位精确、v2-only 截断前缀回退、多 `xt` 候选、hybrid `.torrent` v2 匹配、btih-only hybrid magnet `infohash_v1` 匹配、accepted v2-only 返回 40 位且重复不再 POST、多 btih 冲突 `xt` 在发起任何 qB 请求前拒绝、btih-only hybrid metadata 迁移后返回当前 TorrentID；服务端 E2E：普通用户 409 `torrent_already_exists`、DB 无任务行、零 POST add；超管收养走预查；qB v2-only 首次 40 位 canonical 与重复/实时合并/pause/delete 一致且历史仅 1 行；远端缺失时 Alice 跨用户提交在 POST 前 409 且远端零副作用 |
| N1 | `DownloadTaskRepo::update_status` / `update_fields` 增加 `AND user_id = ? AND id = ?`；引擎 `pause_task`/`resume_task`/`update_task`/`delete_task` 全部传入加载时已校验的 `task.user_id` 与 `task.id`，0 行影响返回 404 且不发布成功事件 | 存储测试：错误 owner/id 不修改行、删除重建后旧快照更新返回 `None` 且 Bob 任务完整；服务端 E2E：Alice 在途 pause 期间任务被删并由 Bob 同 key 重建，Alice 404，Bob 任务行 queued 且元数据完整 |
| N2 + G2 + N4 | Bencode：`name` 与 `name.utf-8` 同时存在时均独立校验非空/长度/UTF-8/安全组件；路径段与根名拒绝尾随 `.`/空格、`:`、Windows 保留设备名（主干大小写不敏感 `CON`/`PRN`/`AUX`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`）；`pieces` 空串返回 `torrent pieces must not be empty` | 新增 bencode 单测：双 name 任一恶意均拒绝、name.utf-8 非法/空/超长、Windows 尾随/冒号/保留名（根名与路径段）、v1/v2/hybrid 空 pieces 拒绝，并验证 `COM0`/`console`/`movie.2024` 等安全名可通过 |
| N5 | `bytes_to_kilobytes` 注释与里程碑文档注明 Transmission RPC 限速最小粒度为 `1 kB/s`（1000 bytes/s），非零亚 kB 值向下取整到 1 kB/s | 代码注释与文档同步 |

## 9. Fix Round 3 修复记录（G1 / N1 边界闭环）

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| G1（2000 条截断） | `QBittorrentClient::find_torrent_unfiltered`/`query_torrents_by_hashes` 改用专用 `serde::de::Visitor` 流式扫描完整 `/torrents/info` 响应，仅反序列化 `hash/infohash_v1/infohash_v2/name` 四个轻量字段，命中后保留唯一匹配并以 `IgnoredAny` 跳过其余元素；`MAX_DOWNLOADER_TORRENTS=2000` 仅保留为展示列表上限，不再截断预查/回查 | 客户端 Mock：2005 条列表、hybrid 目标位于索引 2000，`hashes=` 仅匹配截断 v2 `hash`，btih-only magnet 预查仍命中 `infohash_v1`、返回 duplicate 且零 POST add |
| G1（accepted 后错误） | accepted add 后查询与 `Fails.` 兜底查询不再 `if let Ok` 静默吞错；`ResponseTooLarge`/5xx 等错误向上传播，accepted 分支仅 `Ok(None)` 回退 `expected_hash`，`Fails.` + `Ok(None)` 返回 `InvalidResponse` | 客户端 Mock：POST add 成功后列表返回 500，`add_torrent` 返回 `ClientError::Status{500}` 且不落回 expected_hash；add 请求已发出 1 次 |
| N1（btih-only hybrid 迁移） | 新增 `DownloadTaskRepo::migrate_info_hash`：`BEGIN IMMEDIATE` 事务内校验旧键/目标键，目标被占返回 `Conflict`、源键/owner/id 不匹配返回 `None` 且零写入（目标键已是同一 task 且 owner 相同则幂等返回既有行），成功时仅改 `info_hash` 与 `updated_at`（保留 `id`/`created_at`）；`submit_download` 在 canonical 与旧键不同时原子迁移旧行再 upsert；`list_live_downloads` 按 `infohash_v1`/`infohash_v2` 及 40 位截断前缀匹配任务并尽力迁移；控制操作通过 `DownloaderDriver::resolve_info_hash` 解析当前 TorrentID（40/64 位均能解析到截断 TorrentID），迁移后以当前 ID 下发 pause/resume/update/delete 并写回 | 存储测试：迁移成功/错误 owner/id/目标占用 `Conflict`；客户端与服务端 E2E：btih-only hybrid metadata 到达后（qB TorrentID v1→截断 v2）A 重提交幂等成功且仅 1 行、id/created_at 保留；A 实时列表与超管列表归属正确无重复；B 提交 btih/btmh 均 409 `download_task_exists`；A 用旧 v1 键 pause 仍作用于远端新 TorrentID 并迁移 DB，随后 resume/delete 新键状态正确；服务端 2005 条预查 409 闭环 |

## 10. Fix Round 4 修复记录（multi-xt 走私 + alternate_hash 别名）

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| Critical（multi-xt 掩护认领） | 入口新增 `parse_magnet_infohashes_checked`：按 BEP-9/BEP-52 最多允许 1 个去重 `btih`（40 位）+ 1 个去重 `btmh`（64 位），≥2 个不同同类 hash 返回 `DownloadError::InvalidInput`（422，消息 `磁力链包含多个冲突的 info hash`）；qB 客户端同样在发请求前拒绝；`DownloaderAddOutcome` 新增 `info_hash_v1`/`info_hash_v2` 由 `QbTorrentIdentity` 直接填充（Transmission 为 `None`）；`submit_download` 的 `canonical_existing` 始终严格按 `canonical_hash` 经 `get_by_key_or_alias` 查询，仅当远端 `info_hash_v1`/`info_hash_v2` 同时背书 previous 与 canonical（v1 仅精确，v2 精确或 40 位前缀）才允许迁移旧任务，未获可信证明且 `duplicate` 的非超管直接返回 409 `torrent_already_exists`，不迁移、不建行 | 客户端单测：冲突多 btih 在发起任何 qB 请求前拒绝；服务端 E2E：multi-btih 两种顺序 422、零新增 POST add、无 H1 行；伪造 btih+btmh 两种顺序 409 `torrent_already_exists`、零新增 POST add、Alice 64 位 v2 任务逐字段不变、无 H1 行 |
| Major（旧 v1 别名持久化） | `0005_downloaders.sql` 的 `download_tasks` 新增可空 `alternate_hash TEXT` 及部分唯一索引 `idx_download_tasks_alternate_hash(downloader_id, alternate_hash) WHERE alternate_hash IS NOT NULL`；`DownloadTaskRecord` 内部字段 `#[serde(skip_serializing)]`；`migrate_info_hash` 在 `BEGIN IMMEDIATE` 内校验 `old_hash != new_hash`、检查目标 `new_hash` 在 `info_hash` 与 `alternate_hash` 双列占用，更新为 `info_hash = new_hash, alternate_hash = COALESCE(alternate_hash, old_hash)`；新增 `get_by_key_or_alias` 并在 `upsert_owned`、引擎提交预检、canonical 查询、控制任务加载中使用，旧 v1 在远端删种后仍命中已迁移 v2 行 | 存储测试：schema 列/部分唯一索引；迁移保留 `alternate_hash`、幂等重试、`old==new` 拒绝、目标被 `info_hash`/`alternate_hash` 占用 `Conflict`、key-or-alias upsert 保留 id/键且零双行；服务端 E2E：远端删种后 Bob 旧 v1 提交 409 `download_task_exists`、零 POST add、零双行，Alice 旧 v1 pause 命中 v2 行并写回 paused |
| Major（实时列表吞冲突） | `list_live_downloads` 不再 `let _ = migrate_info_hash`：成功保留归属；`Conflict`/记录消失时 `tracing::warn!` 并清空任务归属（非超管不可见，超管按无主渲染，不冒充新 hash 归属）；其他存储错误记录 `tracing::warn!` | 服务端 E2E：目标 v2 被 Bob 任务的 `alternate_hash` 占用时，超管列表 1 条且 `user_id`/`task_id` 为 null，Alice 列表 total=0，双方 DB 行均未被改写 |

## 11. Fix Round 5 修复记录（前缀伪造 btmh 认领）

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| Critical（前缀伪造 `btmh`） | `trusted_same_torrent_migration` 移除 `is_truncated_hash_pair(previous, canonical)` 独立放行捷径，改为 `remote_attests_hash` 双端背书：`previous_hash != canonical_hash` 且远端同时背书两者；`info_hash_v1` 仅允许精确相等，`info_hash_v2` 允许精确 64 位或 40 位截断前缀；qB `probe_matches_hashes` 改为字段感知（`hash`/`infohash_v1` 仅精确，仅 `infohash_v2` 允许 40 位前缀），过滤查询中由 64 位派生的 40 位前缀只用于拉取候选、匹配仍使用原始 normalized hash，避免控制解析把 `H1+"b"*24` 当成原生 `H1` 的别名；live 列表改为 canonical 精确 + v1 精确 + v2 精确/40 位前缀，不再对 canonical 或 v1 做前缀回退；v2-only Mock 响应补齐 `infohash_v2` 完整 64 位 | 客户端单测：`probe_matches_hashes` 字段语义与伪造前缀拒绝；服务端 E2E：`qbittorrent_prefix_crafted_btmh_cannot_claim_native_v1_task` 覆盖两种参数顺序 409 `torrent_already_exists`、零新增 POST add、DB 无 H1 行、Alice H2 行逐字段不变、live 不误归属、H2 pause 不迁移任务键 |

## 12. Fix Round 6 修复记录（预查与 accepted 扫描对称）

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| Critical（混合候选跳过未过滤预查） | `QBittorrentClient::find_torrent_by_hashes` 删除 `normalized.iter().all(|hash| hash.len() == 40)` 限制：过滤查询与 extra 查询未命中后无条件调用 `find_torrent_unfiltered(&normalized)`，与 accepted 后扫描使用同一字段感知 `probe_matches_hashes` 谓词与同一响应范围；`resolve_torrent_id` 复用该查询路径，同样获得混合/64 位候选的未过滤兜底 | 服务端 E2E：`qbittorrent_mixed_btih_btmh_preflight_blocks_native_hybrid_claim` 两种顺序 409 `torrent_already_exists`、零 POST add、DB 无 P/H1/H2 行、远端原生 hybrid 未修改；既有 2005 条/前缀伪造/混合 hybrid 回归全绿 |

## 13. 配置/环境面与残余未知（kix-discipline）

- 测试均使用本地临时 SQLite 文件、Mock HTTP 服务与固定测试夹具；生产默认路径为真实 data_dir / 真实下载器服务。
- 真实 qBittorrent（v4.6 / v5.x）与 Transmission（3.x / 4.x）未在本次环境做真实进程联调；已按公开 API 契约实现并用 Mock 覆盖，但真实服务版本在 `setShareLimits`、Cookie 命名、`paused`/`stopped` 参数、Transmission `ids` 解析等细节上的差异仍属未验证面。
- qBittorrent 5.x 对**仅 btih 的 hybrid 新 magnet** 的 metadata 迁移时序（TorrentID v1→截断 v2 40 位）及 `infohash_v1`/`infohash_v2` 字段行为目前由复审证据与 Mock 覆盖，未做真实 qBittorrent 进程联调；任务键原子迁移、实时别名匹配与控制解析已由本地回归固定。
- 预查/回查流式扫描不设 2000 条业务上限，但整个 HTTP 响应仍受 `HttpClient` 4 MiB 上限保护；超过上限返回 `ResponseTooLarge` 并 fail-closed（不会静默返回 `duplicate:false`）。超大实例若响应超过 4 MiB 将无法通过预查，这是既有的传输层安全边界。
- 文档对真实 qBittorrent 重复 add 的响应保留兼容口径：部分版本返回 `200 Ok.` 且不暴露 duplicate 信号，旧版可能返回 `Fails.`；预查逻辑不依赖其中任一种响应。
- TLS/反向代理路径未单独做 Mock 覆盖；驱动复用已验证的 `HttpClient`（rustls、同源重定向、4 MiB 流式上限）。
- 传输层超时预算按下载器 `timeout_secs`（1–120 秒）执行；实时聚合外层另有 `timeout_secs + 2s` 硬超时；离线下载器的错误分类依赖底层 reqwest 错误映射。
