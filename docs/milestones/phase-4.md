# Phase 4 — 下载器驱动与「搜・刮・下」完整闭环（里程碑 #3）

**分支**：`feat/p4-downloaders`  
**基线**：`cbdfb0b`（Route A 净化后的 `omni-*` main）  
**提交身份**：`tuoro <76653840+tuoro@users.noreply.github.com>`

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
- `DownloadTaskRepo::upsert`：按 `(downloader_id, info_hash)` 幂等；冲突更新时**不覆盖 `user_id` 与 `created_at`**（首提交者拥有任务）。`DownloadService` 在提交前/后做所有权校验：其他普通用户重复提交同一 hash 返回 `409 download_task_exists`，不会劫持任务。
- `credential_migration::validate_all_credentials` 增加 `downloaders.password` 校验；preflight/backfill 路径同样覆盖该列（若出现裸明文则在同一回填事务内加密，常态启动严格 fail-closed）。

## 2. 驱动层（`omni-clients`）

### 2.1 纯 Rust Bencode / InfoHash

- `bencode.rs`：零外部 bencode 依赖，仅复用 workspace `sha1`/`sha2`；无 `unsafe`。
- 严格校验整数（无前导零/`-0`/溢出）、字节串长度、字典键唯一、尾随字节、深度 ≤ 64、总字节 ≤ 4 MiB、`name`/`name.utf-8` UTF-8 与长度、`length` 与 `files` 互斥及总大小溢出。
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

- `POST /api/v2/auth/login` 表单登录，缓存 `SID`（兼容 `QBT_SID*` 命名）；401/403 清除会话、重新登录并**最多重试 1 次**。
- `GET /api/v2/app/version`（测试连接）、`GET /api/v2/torrents/info`（归一化状态/速度/进度/ETA/大小/路径/分类/标签）。
- `POST /api/v2/torrents/add`：磁力链走表单 `urls`；`.torrent` 走纯 Rust 构造的 `multipart/form-data`（`torrents` 原始字节 + `savepath/category/tags/paused/ratioLimit/seedingTimeLimit/dlLimit/upLimit`）。`Fails.` 时按 hash 查询列表，已存在则作为 `duplicate` 幂等成功。
- 控制：`pause`（404 回退 v5 `/stop`）、`resume`（404 回退 `/start`）、`delete`（`deleteFiles`）、`setDownloadLimit`、`setUploadLimit`、`setCategory`、`addTags`、`setShareLimits`、`setLocation`。

### 2.4 Transmission JSON-RPC

- `POST /transmission/rpc` + HTTP Basic Auth；409 读取 `X-Transmission-Session-Id` 存入有界会话并自动重试一次；持续 409 不再循环。
- `session-get`、`torrent-add`（`filename` 磁力链 / base64 `metainfo` `.torrent` 字节，精确区分 `torrent-added` 与 `torrent-duplicate`）、`torrent-get`、`torrent-start/stop/remove`（`delete-local-data`）、`torrent-set`（限速/标签/分享率）、`torrent-set-location`。
- 控制操作先通过 `torrent-get` 将规范 hash 解析为数字 `id` 再调用标准 RPC（不依赖非标准 hash 参数）。
- 说明：Transmission 无分类与做种时长上限概念，`category`/`seeding_time_limit` 在 Transmission 路径忽略；qBittorrent 的标签更新使用 `addTags` 追加语义。

### 2.5 `.torrent` 安全拉取

- `DownloadService` 对 `http(s)` 种子链接统一由服务端拉取：`SiteRepo` 取已解密站点记录，`resolve_site_url` 强制同源/标准升级，`HttpClient::site_get` 注入 `cookie/ua/apikey/token` 并受 4 MiB 流式上限与站点流控约束；Bencode 校验通过后把原始字节推给下载器（私有 PT 站点不依赖下载器自身 Cookie/IP）。
- 普通用户提交 `http(s)` 必须携带 `site_id`，且站点必须存在并 `is_active == true`；与站点不同源直接拒绝（SSRF 防线）。未携带 `site_id` 的裸 `http(s)` 仅允许 `Superuser`。
- 磁力链不发起服务端抓取，直接解析 `info_hash` 并推送。

## 3. 服务层（`omni-engine`）

`DownloadService` 挂入 `AppState`，覆盖：

- `submit_download`：支持 `enclosure`（magnet/http(s)）或 `torrent_cache`（按缓存 hash 精确取回，走同一站点安全拉取路径）；缺省下载器取 `is_default && is_active`；成功（含 duplicate）后原子 upsert 任务并发布 `OmniEvent::DownloadAdded`。
- `list_live_downloads`：`FuturesUnordered` 并发查询活跃下载器（最多 64 台），每台独立超时（`timeout_secs + 2s`）隔离；失败写入 `warnings` 不拖垮健康下载器；按 `(downloader_id, info_hash)` 合并任务元信息；普通用户仅见本人任务；硬上限：每下载器最多 2000 条、合并最多 10000 条。
- `pause_task` / `resume_task` / `update_task` / `delete_task`：仅超级管理员或任务所属 `user_id` 可操作；同步更新任务状态/字段；删除调用下载器（`NotFound` 幂等）后标记 `deleted`；发布 `DownloadUpdated` / `DownloadDeleted` 事件。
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
| 测试 | `cargo test --workspace` | ✅ **34 个测试二进制 / 521 passed / 0 failed** |

Phase 4 新增覆盖：

- `omni-clients` lib：Bencode/InfoHash 19 项（单文件/多文件精确 SHA-1 向量、v2 SHA-256、畸形/深度/超限拒绝、magnet hex/base32/btmh）；驱动单测 7 项（qB/Transmission 映射、会话 TTL、控制注册表上限与 Debug 脱敏）。
  - `omni-clients/tests/downloaders.rs` 5 项：Mock qBittorrent 全链路（SID 缓存、403 单次重登、multipart 上传原始字节、magnet 添加、重复幂等、列表/暂停/恢复/限速/分类/标签/路径/删除、密码与 SID 零泄露、v5 `/stop`/`/start` 回退）；Mock Transmission 全链路（409 握手单次重试、Basic Auth 脱敏、base64 `metainfo` 与 magnet、`torrent-duplicate`、列表/控制/删除、持续 409 不循环）。
- `omni-storage/tests/downloaders.rs` 15 项：0005 迁移表/列/索引/版本；密码密文落库与 DB+WAL 零明文扫描；正确 AAD 解密、篡改/错密钥/跨行 AAD 挪用 fail-closed；`[REDACTED]`/缺省保留、`null` 清空；`is_default` 原子单选；名称大小写冲突；base_url 拒绝 userinfo/query/fragment/控制字符/ftp；任务 upsert 幂等保留首 owner/created_at；用户过滤分页；downloader/user 级联删除、site SET NULL；凭据迁移全库校验与回填后明文 fail-closed。
- `omni-server/tests/phase4_downloaders.rs` 3 项：
  1. 下载器 CRUD、脱敏、校验、默认唯一、会话驱逐、角色边界；
  2. **P0 端到端闭环**：Mock TMDB + Mock PT 站点（加密 Cookie）+ Mock qBittorrent & Transmission：登录 → 建站点与下载器 → 搜索媒体并评分排序 → 选最高分种子 → 带站点 Cookie 拉 `.torrent` 算 infohash → 推送下载 → 实时进度合并 → 暂停/恢复/更新/删除 → 历史与事件；
  3. 安全与隔离：普通用户跨源 SSRF 被拒且内网零命中、停用站点被拒、裸 HTTP 仅超管、他人任务不可见/不可操作/重复提交 409、离线下载器进入 warnings 且不阻塞健康下载器。

## 6. 稳态 RSS 压测（release）

脚本 `scripts/rss_benchmark.py` 新增有状态 Mock 下载器（qBittorrent v2 + Transmission JSON-RPC）与每轮下载器回合：推送 4 个任务（qB/TR 混合）、实时进度查询、暂停/恢复/限速/标签/路径更新、删除并校验清空。预算门禁更新为稳态 ≤ 26 MB、恶意轮峰值 ≤ 29 MB、增长 < 2 MB。

实测（`--rounds 6 --warmup-rounds 2`，采样间隔 15 ms）：

- 稳态各轮结束 RSS：`25536, 25552, 25952, 26128, 26208, 26208 KB`
- 稳态峰值：**26208 KB（25.59 MB）≤ 26 MB**
- 增长（round1→last）：**672 KB < 2 MB**
- 恶意轮结束 RSS：**26336 KB（25.72 MB）**
- 运行时峰值（含恶意轮）：**26336 KB（25.72 MB）≤ 29 MB**
- 结果：`PASS: steady and peak RSS within budget`

## 7. 配置/环境面与残余未知（kix-discipline）

- 测试均使用本地临时 SQLite 文件、Mock HTTP 服务与固定测试夹具；生产默认路径为真实 data_dir / 真实下载器服务。
- 真实 qBittorrent（v4.6 / v5.x）与 Transmission（3.x / 4.x）未在本次环境做真实进程联调；已按公开 API 契约实现并用 Mock 覆盖，但真实服务版本在 `setShareLimits`、Cookie 命名、`paused`/`stopped` 参数、Transmission `ids` 解析等细节上的差异仍属未验证面。
- TLS/反向代理路径未单独做 Mock 覆盖；驱动复用已验证的 `HttpClient`（rustls、同源重定向、4 MiB 流式上限）。
- 传输层超时预算按下载器 `timeout_secs`（1–120 秒）执行；实时聚合外层另有 `timeout_secs + 2s` 硬超时；离线下载器的错误分类依赖底层 reqwest 错误映射。
