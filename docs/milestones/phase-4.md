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
- `download_tasks`：`id, downloader_id, user_id, info_hash, title, site_id, site_name, media_type, media_source, media_id, season, episodes, save_path, category, tags, size_bytes, status, created_at, updated_at`；外键 `downloader_id → downloaders ON DELETE CASCADE`、`user_id → users ON DELETE CASCADE`、`site_id → sites ON DELETE SET NULL`。
  - `ux_download_tasks_downloader_hash(downloader_id, info_hash)` 唯一键；`ix_download_tasks_user_created(user_id, created_at DESC)`。
  - `media_type` / `status` 带 CHECK 约束，仅允许英文强类型值。

### 1.2 仓储与 AEAD

- `DownloaderRecord` 自定义 `Debug` 与 `Serialize`：`password` 非空时输出 `"[REDACTED]"`，空/NULL 输出 `null`。
- `DownloaderRepo::create`：先插入 `password = NULL` 取得 `id`，再在**同一事务**内用 `CredentialVault::encrypt_field("downloaders", "password", id, ...)` 回写密文；AAD 精确为 `omnipilot:v1:downloaders:password:{id}`。SQLite 主文件与 WAL 中无明文密码。
- `DownloaderRepo::update`：缺省密码或 `"[REDACTED]"` 保留旧密文；`null` 显式清空；新值重新加密。任何更新/删除由 API 层调用 `HttpClient::evict_downloader(id)` 驱逐会话缓存。
- 读取时对非空密码强制校验 `enc:v1:` 前缀并按行 AAD 解密，篡改、错密钥、跨行密文挪用全部 fail-closed。
- `DownloadTaskRepo::upsert` / `upsert_owned`：按 `(downloader_id, info_hash)` 幂等；`upsert` 等价于 `upsert_owned(task, false)`。事务内先查既有行：其他用户任务在 `allow_takeover=false` 时**零写入回滚**并返回 `StorageError::Conflict`；同 owner 或 `allow_takeover=true` 才更新内容字段（`created_at` 始终保留，显式接管同时写入 `user_id`）。`DownloadService` 使用 `upsert_owned(&new_task, actor.is_superuser)` 并把存储冲突映射为 `409 download_task_exists`，不再依赖写入后的归属检查。
- `credential_migration::validate_all_credentials` 增加 `downloaders.password` 校验；preflight/backfill 路径同样覆盖该列（若出现裸明文则在同一回填事务内加密，常态启动严格 fail-closed）。

## 2. 驱动层（`omni-clients`）

### 2.1 纯 Rust Bencode / InfoHash

- `bencode.rs`：零外部 bencode 依赖，仅复用 workspace `sha1`/`sha2`；无 `unsafe`。
- 严格校验整数（无前导零/`-0`/溢出）、字节串长度、字典键唯一、尾随字节、深度 ≤ 64、总字节 ≤ 4 MiB、`name`/`name.utf-8` UTF-8 与长度、`length` 与 `files` 互斥及总大小溢出。
- 路径与结构加固：`files[*].path`（及可选 `path.utf-8`）必须是非空列表，每段为非空合法 UTF-8，拒绝 `.`/`..`、`/`、`\`、NUL 与控制字符；缺失 `path` 的条目直接拒绝；`name` 同样拒绝路径分隔符与控制字符。`pieces` 必须是字节串且长度（存在时）为 20 的倍数；`meta version` 仅接受缺省/1/2，其余拒绝。
- 提取顶层 `info` 字典**原始字节切片**（不重编码）计算 SHA-1 → 40 位小写十六进制；`meta version == 2` 且无 `pieces` 时计算 SHA-256 → 64 位小写十六进制。
- `parse_magnet_infohash` 支持 `urn:btih:` 40 位 hex、32 位 base32 归一化，以及 `urn:btmh:` 64 位 hex（含 `1220` 前缀）。
- `normalize_info_hash` 统一 API 路径/任务表 hash 为 40/64 位小写 hex。

### 2.2 统一驱动与有界控制状态

- `DownloaderDriver` 枚举统一 qBittorrent / Transmission 的 `test_connection / add_torrent / list_torrents / pause / resume / delete / update`。
- `HttpClient` 新增 `ProviderKind::Downloader`（独立数据源信号量），复用共享 `reqwest` 客户端（rustls、同源/标准升级重定向、4 MiB 流式上限）。
- `DownloaderControlRegistry`（`moka` 硬容量 64、空闲 65 分钟过期）按 `downloader_id` 隔离：
  - 单下载器 `Semaphore(4)`；
  - `CircuitBreaker`；
  - 有界会话缓存（qB Cookie / Transmission Session-Id，TTL 30 分钟）。
- 请求顺序固定为：单下载器信号量 → 下载器数据源信号量 → 全局信号量，等待受本次请求超时预算约束。
- 错误脱敏：请求体/URL/请求头值不进入 `Debug`；错误文本精确脱敏密码、Cookie、Basic 认证头、Session-Id 与额外 secrets；响应头仅保留 `set-cookie` / `x-transmission-session-id` / `content-type` 且限量截断。

### 2.3 qBittorrent WebUI API v2

- `POST /api/v2/auth/login` 表单登录，缓存 `SID`（兼容 `QBT_SID*` 命名）；登录与 401/403 重登由按 `downloader_id` 隔离的异步互斥锁 single-flight 串行化：并发冷启动只登录一次，并发 403 仅首个请求真正重登，其余请求复用已刷新的 `SID` 后重试；每个请求**最多重试 1 次**。
- `GET /api/v2/app/version`（测试连接）、`GET /api/v2/torrents/info`（归一化状态/速度/进度/ETA/大小/路径/分类/标签）。
- `POST /api/v2/torrents/add`：磁力链走表单 `urls`；`.torrent` 走纯 Rust 构造的 `multipart/form-data`（`torrents` 原始字节 + `savepath/category/tags/paused/ratioLimit/seedingTimeLimit/dlLimit/upLimit`）。`Fails.` 时按 hash 查询列表，已存在则作为 `duplicate` 幂等成功。
- 控制：`pause`（404 回退 v5 `/stop`）、`resume`（404 回退 `/start`）、`delete`（`deleteFiles`）、`setDownloadLimit`、`setUploadLimit`、`setCategory`、`addTags`、`setShareLimits`、`setLocation`。

### 2.4 Transmission JSON-RPC

- `POST /transmission/rpc` + HTTP Basic Auth；409 读取 `X-Transmission-Session-Id` 存入有界会话并自动重试一次；持续 409 不再循环。
- `session-get`、`torrent-add`（`filename` 磁力链 / base64 `metainfo` `.torrent` 字节，精确区分 `torrent-added` 与 `torrent-duplicate`）、`torrent-get`、`torrent-start/stop/remove`（`delete-local-data`）、`torrent-set`（限速/标签/分享率）、`torrent-set-location`。
- 控制操作先通过 `torrent-get` 将规范 hash 解析为数字 `id` 再调用标准 RPC（不依赖非标准 hash 参数）。
- 限速单位：API 统一 bytes/s，Transmission RPC 使用 KB/s；写入向上取整且至少 1 KB/s（0 表示关闭限速），读取时乘 1024 还原；`torrent-duplicate` 分支不执行 `torrent-set`，避免修改既有任务限速。
- 说明：Transmission 无分类与做种时长上限概念，`category`/`seeding_time_limit` 在 Transmission 路径忽略；qBittorrent 的标签更新使用 `addTags` 追加语义。

### 2.5 `.torrent` 安全拉取

- `DownloadService` 对 `http(s)` 种子链接统一由服务端拉取：`SiteRepo` 取已解密站点记录，`resolve_site_url` 强制同源/标准升级，`HttpClient::site_get` 注入 `cookie/ua/apikey/token` 并受 4 MiB 流式上限与站点流控约束；Bencode 校验通过后把原始字节推给下载器（私有 PT 站点不依赖下载器自身 Cookie/IP）。
- 普通用户提交 `http(s)` 必须携带 `site_id`，且站点必须存在并 `is_active == true`；与站点不同源直接拒绝（SSRF 防线）。未携带 `site_id` 的裸 `http(s)` 仅允许 `Superuser`。
- 磁力链不发起服务端抓取，直接解析 `info_hash` 并推送。

## 3. 服务层（`omni-engine`）

`DownloadService` 挂入 `AppState`，覆盖：

- `submit_download`：支持 `enclosure`（magnet/http(s)）或 `torrent_cache`（按缓存 hash 精确取回，走同一站点安全拉取路径；指定 `site_id` 时校验其域名与缓存项 `domain` 一致，不一致返回 422）；缺省下载器取 `is_default && is_active`。采纳下载器返回的规范 info hash（`outcome.info_hash`，缺省回退本地 hash）作为任务键并用于本地归属/查重；普通用户若下载器返回 `duplicate` 且本地无对应记录，返回 `409 torrent_already_exists` 且不写任务行，仅 Superuser 可显式收养未入库远端任务；成功（含合法 duplicate）后原子 upsert 并发布 `OmniEvent::DownloadAdded`。
- `list_live_downloads`：`FuturesUnordered` 并发查询活跃下载器（最多 64 台），每台独立超时（`timeout_secs + 2s`）隔离；失败写入 `warnings` 不拖垮健康下载器；按 `(downloader_id, info_hash)` 合并任务元信息；普通用户仅见本人任务；硬上限：每下载器最多 2000 条、合并最多 10000 条。
- `pause_task` / `resume_task` / `update_task` / `delete_task`：仅超级管理员或任务所属 `user_id` 可操作；同步更新任务状态/字段；删除调用下载器（`NotFound` 幂等）后标记 `deleted`；发布 `DownloadUpdated` / `DownloadDeleted` 事件。`pause_task`/`resume_task` 在并发删除导致 `update_status` 返回 `None` 时返回 404，不发布虚假的 `DownloadUpdated` 事件。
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
| 测试 | `cargo test --workspace` | ✅ **34 个测试二进制 / 528 passed / 0 failed** |

Phase 4 新增覆盖：

- `omni-clients` lib：Bencode/InfoHash 20 项（单文件/多文件精确 SHA-1 向量、v2 SHA-256、畸形/深度/超限拒绝、magnet hex/base32/btmh）；驱动单测 7 项（qB/Transmission 映射、会话 TTL、控制注册表上限与 Debug 脱敏）。
  - `omni-clients/tests/downloaders.rs` 6 项：Mock qBittorrent 全链路（SID 缓存、403 单次重登、并发冷启动/并发 403 single-flight、multipart 上传原始字节、magnet 添加、重复幂等、列表/暂停/恢复/限速/分类/标签/路径/删除、密码与 SID 零泄露、v5 `/stop`/`/start` 回退）；Mock Transmission 全链路（409 握手单次重试、Basic Auth 脱敏、base64 `metainfo` 与 magnet、`torrent-duplicate` 不改既有任务限速、KB/s↔bytes/s 往返、列表/控制/删除、持续 409 不循环）。
- `omni-storage/tests/downloaders.rs` 16 项：0005 迁移表/列/索引/版本；密码密文落库与 DB+WAL 零明文扫描；正确 AAD 解密、篡改/错密钥/跨行 AAD 挪用 fail-closed；`[REDACTED]`/缺省保留、`null` 清空；`is_default` 原子单选；名称大小写冲突；base_url 拒绝 userinfo/query/fragment/控制字符/ftp；任务 upsert 幂等保留首 owner/created_at、异 owner 零写入冲突、显式接管、并发提交仅一成功且不覆盖胜者元数据；用户过滤分页；downloader/user 级联删除、site SET NULL；凭据迁移全库校验与回填后明文 fail-closed。
- `omni-server/tests/phase4_downloaders.rs` 7 项：
  1. 下载器 CRUD、脱敏、校验（含 `base_url` 控制字符 422 `validation_error`）、默认唯一、会话驱逐、角色边界；
  2. **P0 端到端闭环**：Mock TMDB + Mock PT 站点（加密 Cookie）+ Mock qBittorrent & Transmission：登录 → 建站点与下载器 → 搜索媒体并评分排序 → 选最高分种子 → 带站点 Cookie 拉 `.torrent` 算 infohash → 推送下载 → 实时进度合并 → 暂停/恢复/更新/删除 → 历史与事件；并覆盖 `torrent_cache` 与 `site_id` 域名不一致 422；
  3. 安全与隔离：普通用户跨源 SSRF 被拒且内网零命中、停用站点被拒、裸 HTTP 仅超管、他人任务不可见/不可操作/重复提交 409、离线下载器进入 warnings 且不阻塞健康下载器；
  4. qBittorrent 远端已有任务：普通用户 duplicate 提交 409 `torrent_already_exists`、无任务行、pause/PATCH/delete 404、远端元数据未变；超管可显式收养；
  5. Transmission 远端已有任务：普通用户 409 且远端限速/标签/路径不变，超管收养亦不触发 `torrent-set`；
  6. Alice/Bob 并发提交同 hash：一个 201 一个 409，胜者 title/save_path/category/tags/status/user_id 与远端元数据未被覆盖；
  7. 引擎采纳下载器返回的规范 hash：btmh 64 位 magnet → 201 返回 40 位规范 hash，历史/实时合并/暂停/删除均按规范 hash 命中，其他用户按规范 hash 查重 409。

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
| M1 | Transmission 限速 API bytes/s 与 RPC KB/s 双向换算（写入向上取整至少 1 KB/s，读取乘 1024） | 1_048_576 bytes/s ↔ 1024 KB/s 覆盖 add/update/list，1 byte/s → 1 KB/s；重复添加不改限速 |
| M2 | 引擎采纳下载器返回的规范 `info_hash`（缺省回退本地 hash），本地查重/任务键/事件/响应/实时合并统一使用规范 hash | btmh 64 位 magnet 经 Mock Transmission 返回 40 位规范 hash：201 返回规范 hash、历史与实时合并命中、pause/delete 成功、其他用户按规范 hash 409 |
| M3 | `validate_base_url` 在 `Url::parse` 前拒绝任意控制字符；下载器/下载错误映射补充 `StorageError::InvalidData` → 422 `validation_error` | `POST /api/v1/downloaders` 携带换行 `base_url` 返回 422 且 `code=="validation_error"` |
| M4 + m1 | Bencode 解析加固：`files[*].path` 非空合法 UTF-8 列表且拒绝 `.`/`..`、分隔符、NUL/控制字符，缺失 `path` 拒绝；`name` 同样校验；`pieces` 必须为字节串且长度为 20 的倍数；`meta version` 仅允许缺省/1/2 | `["..","evil"]`、`name="../evil"`、缺失 path、v2 `pieces=i0e`、非字节 pieces、v1 pieces 长度非 20 倍数、未知 meta version 全部拒绝 |
| m2 | qBittorrent 登录按 `downloader_id` 异步 single-flight：并发冷启动只登录一次；并发 401/403 仅首个真正重登，其余复用刷新后的 `SID` 重试 | 4 并发冷启动 `login_count==1`；轮换 SID 后 4 并发请求仅新增 1 次登录且全部成功 |
| m4 | `torrent_cache` 指定 `site_id` 时校验站点域名与缓存项 `domain` 一致，不一致返回 422 | P0 E2E 中另一启用站点提交缓存 hash 返回 422 且不产生任务 |
| m5 | `pause_task`/`resume_task` 检查 `update_status` 返回值，任务并发删除返回 404 且不发布 `DownloadUpdated` | 代码路径保证；删除/状态更新沿用既有回归 |
| m7 | 里程碑文档去除提交身份邮箱字面量，并同步修复记录、最终测试数与 RSS 数据 | 本文件 |

说明：按 C2 契约，Superuser 重复提交其他用户已有任务会显式接管并更新 `user_id`（`created_at` 保留）；普通用户仍受归属冲突保护。

## 8. 配置/环境面与残余未知（kix-discipline）

- 测试均使用本地临时 SQLite 文件、Mock HTTP 服务与固定测试夹具；生产默认路径为真实 data_dir / 真实下载器服务。
- 真实 qBittorrent（v4.6 / v5.x）与 Transmission（3.x / 4.x）未在本次环境做真实进程联调；已按公开 API 契约实现并用 Mock 覆盖，但真实服务版本在 `setShareLimits`、Cookie 命名、`paused`/`stopped` 参数、Transmission `ids` 解析等细节上的差异仍属未验证面。
- TLS/反向代理路径未单独做 Mock 覆盖；驱动复用已验证的 `HttpClient`（rustls、同源重定向、4 MiB 流式上限）。
- 传输层超时预算按下载器 `timeout_secs`（1–120 秒）执行；实时聚合外层另有 `timeout_secs + 2s` 硬超时；离线下载器的错误分类依赖底层 reqwest 错误映射。
