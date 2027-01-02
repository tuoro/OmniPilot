# OmniPilot

**单二进制、纯 Rust 编写的自托管媒体中枢与 AI 原生（MCP-First）自动化平台。**

**[在线演示](https://tuoro.github.io/OmniPilot/)**：在浏览器里直接操作同一套网页界面。数据都是示例，不会真的搜索或下载，刷新后恢复原样。

一个极轻的二进制文件即可同时提供：官方 Web 界面、多站点聚合搜源与确定性评分、自动追更与下载入库整理、原生 MCP AI 助手接入，以及可选开启的内置纯直出媒体服务端（**Emby** / **OpenSubsonic** / **Audiobookshelf**）。

- **100% 纯 Rust 后端**（全局 `unsafe_code = "forbid"`，`mimalloc` 分配器，稳态内存约 ~30 MB）
- **单二进制开箱即用**（内嵌 Vue 3 + TypeScript 官方 Web UI，零运行时外部依赖）
- **零 FFmpeg / 纯直出架构**（硬件解码交给播放器，不占用 NAS CPU）
- **GPL-3.0-only** 开源许可

---

## 核心功能

### 1. 影视聚合搜源、确定性评分与追更
- **多源流式搜索（SSE）**：并发聚合 NexusPHP / JSON / Torznab 站点，实时回传站点进度与结果，自动结合 TMDB / 豆瓣元数据识别。
- **自定义优先级方案**：支持硬过滤（分辨率、片源、HDR、做种数、体积、关键词、免费/H&R）+ 25 项可调评分权重 + 自定义加减分规则，每条片源可展开完整评分依据。
- **自动化追更**：按集追踪剧集与等待片源电影，支持 7 日排期日历、定时巡检、已入库自动去重与多成员按用户隔离。

### 2. 下载器联动与自动化入库整理
- **原生下载器集成**：支持 qBittorrent WebUI v2 与 Transmission JSON-RPC，完整解析 BEP 52 v2-only / hybrid 种子；实时速度曲线、限速、批量暂停/恢复与历史记录。
- **播放时自动限速（可选，默认关闭）**：有人通过内置媒体服务在外网播放时，自动压低 qBittorrent / Transmission 的上传（局域网播放时可压低下载；Transmission 里单独设为不受全局限制的任务除外），多台下载器平分总额，播放停止约 45 秒后恢复原来的限速（播放器直接断开、没有通知停止时，再多等约 90 秒）；期间你在下载器里自己改了或关掉了限速，就以你的为准（改得比当时的目标高，要等播放结束才生效；qBittorrent 原本不限速时改回 0 分不出来，会再次限速，请改为调用下述接口的 `/restore` 手动解除）；正常停止 OmniPilot 时会先恢复原来的限速，异常退出或当时连不上下载器的，下次启动会自动恢复。目前通过超管接口 `/api/v1/system/playback-throttle` 配置。
- **目录监控与安全转移**：支持硬链接、符号链接、复制与移动（跨盘原子落盘），自动模板重命名、写入 NFO 与封面、刷新外部 Emby / Jellyfin / Plex 媒体库，并支持一键回滚（硬链接回滚不影响做种源文件）。
- **独立原地影视刮削**：不移动文件即可对已整理影片或已入库媒体库补刮 NFO / 海报 / 背景图，支持手动指定 TMDB ID 纠偏与自动触发内置 Emby 增量扫描；可通过超管 REST API 或 MCP 工具调用。
- **音乐标签与整理**：内置纯 Rust 音频标签解析与封面提取、本地音乐库扫描及 MusicBrainz 匹配写回。

### 3. 可选内置纯直出媒体服务（默认全部关闭）
所有内置媒体协议均采用 **独立端口 + 默认关闭** 设计——关闭时零端口监听、零后台任务、零额外内存占用；开启后 100% 原文件 Range 206 直出（无服务端转码、无 `ffprobe` 依赖）：

| 协议服务 | 默认端口 | 环境变量开关 | 适用场景与常见客户端 |
| --- | --- | --- | --- |
| **Emby Direct Play** | `8096` | `OMNIPILOT_EMBY_ENABLED=true` | 电影 / 剧集 / 音乐直出，双挂载 `/` 与 `/emby/*`；纯 Rust MKV/MP4 章节解析、NFO 优先、外部片头/片尾标记槽位与中立可选 `.strm`（单库默认关 + 白名单 fail-closed + 302 直跳零出网）。适配 Infuse、VidHub、SenPlayer 等。 |
| **OpenSubsonic** | `4533` | `OMNIPILOT_SUBSONIC_ENABLED=true` | 音乐原盘直出，支持 JSON/XML 双格式、`apiKey`、Argon2id 口令及隔离加密的专属应用密码（不弱化主登录密码）。适配 Symfonium、Amperfy、Feishin 等。 |
| **Audiobookshelf** | `13378` | `OMNIPILOT_ABS_ENABLED=true` | 有声书直出（单文件 M4B 章节解析 + 多文件目录有声书），支持精确到秒的断点续听同步。适配 Plappa、ShelfPlayer、Prologue 等。 |

### 4. MCP-First AI 助手与插件生态
- **原生 MCP Server（`/api/v1/mcp`）**：在控制中心一键生成 Claude Desktop / Cursor / Antigravity 配置；支持最小权限 Scoped Key（明文仅签发时显示一次）、限流与完整调用审计。
- **自动化模块与 Webhook**：内置 5 个可独立开关的自动化模块、多渠道消息通知与带标准契约的外部 Webhook。

### 5. 原地影视刮削 API 与 MCP 工具
- `POST /api/v1/scrape/path`：对 `library_roots`（`movies` / `tvshows`，需已启用）或 `watch_directories.target_dir` 内的指定路径原地刮削。请求体支持 `path`、`media_type?`、`tmdb_id?`、`overwrite_nfo?`（默认 `false`）、`overwrite_artwork?`（默认 `false`）、`download_artwork?`（默认 `true`）、`dry_run?`（默认 `false`）、`limit?`（默认 `200`，上限 `500`）。
- `POST /api/v1/library/roots/{id}/scrape`：按媒体库根目录 ID 原地补刮；请求体可省略或为空对象，支持 `overwrite_nfo?`、`overwrite_artwork?`、`download_artwork?`、`dry_run?`、`limit?`、`rescan_after?`（默认 `true`）。仅支持电影库 / 剧集库；音乐库与有声书库返回 422 并提示使用 `/api/v1/music/*` 接口。非预览且实际写入至少 1 份 NFO / 图片时自动触发内置 Emby 增量扫描。
- 两个端点均要求超级管理员鉴权（Bearer 或 `X-API-Key`，不接受资源 Cookie），并受独立并发信号量限流（满载返回 429）。返回结构化 `ScrapeReport`：`dry_run`、`root_id`、相对 `target_path`、`total_scanned`、`scraped`、`skipped`、`failed`、`nfo_written_count`、`artwork_written_count`、`rescanned`、`truncated` 与逐项 `items`（`relative_path`、`status`、`title`、`year`、`tmdb_id`、`season`、`episode`、各写入标记及脱敏 `error`）。
- 原生 MCP 工具：`scrape_path`（参数 `path` + 上述刮削选项）与 `scrape_library_root`（参数 `root_id` + 上述刮削选项与 `rescan_after`），需要 `scrape:write` Scope 且仅超级管理员可用，调用纳入 MCP 审计与输出脱敏。
- 安全边界：严格根目录 containment、拒绝相对路径 / `..` / 控制字符 / UNC 设备路径；逐段符号链接校验（根目录、中间目录、视频文件与 NFO / 图片目标），同目录 `create_new` 临时文件 + `sync_all` + 原子 `rename` 落盘；海报下载沿用公网地址校验与固定 IP 直连，单图上限 16 MiB 并校验 JPEG / PNG / WebP 魔数；`tmdb_id` 仅允许单视频 / 单影片目录 / 单剧集目录。

---

## 快速开始

### 1. 构建单二进制（含内嵌 Web UI）

需要 **Rust（stable）** 与 **Node.js 20+**（若仅构建纯后端 API，可跳过前端构建步骤，服务端会自动安全回退为纯 API 模式）：

```bash
# 构建官方 Web UI（编译期由 rust-embed 自动内嵌进二进制）
cd web && npm ci && npm run build && cd ..

# 编译 Release 单二进制
cargo build --release -p omni-server
```

### 2. 启动服务

```bash
./target/release/omnipilot serve --host 0.0.0.0 --port 3001 --data-dir ./data
```

启动后在浏览器访问 `http://127.0.0.1:3001`：
1. 首次启动会自动进入 `/setup` 创建管理员账号与 API 密钥；
2. 登录后在「控制中心」配置 TMDB、站点、下载器、监控目录与 AI MCP 密钥即可使用。

<details>
<summary>无界面 / CLI 初始化与健康检查示例</summary>

```bash
# 健康探针
curl -s http://127.0.0.1:3001/health/live
curl -s http://127.0.0.1:3001/health/ready
curl -s http://127.0.0.1:3001/api/v1/system/info

# 首次初始化管理员
curl -s -X POST http://127.0.0.1:3001/api/v1/auth/initialization \
  -H 'content-type: application/json' \
  -d '{"username":"admin","password":"<strong-password>","confirm_password":"<strong-password>","api_key":"<16-256-ascii-key>"}'

# 登录获取 Bearer Token
curl -s -X POST http://127.0.0.1:3001/api/v1/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"admin","password":"<strong-password>"}'
```

</details>

---

## 环境变量配置

未显式指定密钥时，OmniPilot 会自动使用 CSPRNG 生成并持久化到 `{data_dir}`（权限 `0600`）；生产环境建议妥善备份数据目录或通过环境变量注入。

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `OMNIPILOT_HOST` | `0.0.0.0` | 主服务（Web UI + REST/SSE/MCP）监听地址 |
| `OMNIPILOT_PORT` | `3001` | 主服务监听端口（`0` 为系统分配临时端口） |
| `OMNIPILOT_DATA_DIR` | `./data` | 数据目录（SQLite 数据库与自动生成的密钥文件） |
| `OMNIPILOT_API_PREFIX` | `/api/v1` | API 路由前缀（内嵌 Web UI 会自动适配） |
| `OMNIPILOT_DB_URL` | `{data_dir}/omnipilot.db` | 可选 SQLite 数据库 URL 覆盖 |
| `OMNIPILOT_SECRET_KEY` | 自动生成 | JWT 认证签名密钥（≥ 32 字节） |
| `OMNIPILOT_RESOURCE_SECRET_KEY` | 自动生成 | SSE / 封面资源 Cookie 签名密钥（≥ 32 字节） |
| `OMNIPILOT_VAULT_KEY` | 自动生成 | 数据库敏感凭据静态加密（AEAD）主密钥（≥ 32 字节） |
| `OMNIPILOT_TRUSTED_PROXIES` | 空（不信任） | 反向代理自己的 IP/CIDR，逗号分隔（如 `127.0.0.1`）；不要填整个局域网，否则局域网里的设备可以伪造来源 IP。默认忽略 `X-Forwarded-*` |
| `OMNIPILOT_EMBY_ENABLED` | `false` | 是否开启内置 Emby Direct Play 服务 |
| `OMNIPILOT_EMBY_BIND` | `0.0.0.0:8096` | 内置 Emby 监听地址 |
| `OMNIPILOT_SUBSONIC_ENABLED` | `false` | 是否开启内置 OpenSubsonic 音乐服务 |
| `OMNIPILOT_SUBSONIC_BIND` | `0.0.0.0:4533` | 内置 OpenSubsonic 监听地址 |
| `OMNIPILOT_ABS_ENABLED` | `false` | 是否开启内置 Audiobookshelf 有声书服务 |
| `OMNIPILOT_ABS_BIND` | `0.0.0.0:13378` | 内置 Audiobookshelf 监听地址 |

> OmniPilot 使用 SQLite WAL 与读/写连接池分离（多连接只读池 + 单连接 FIFO 写池）。请将 `OMNIPILOT_DATA_DIR` 放在本地磁盘或本地 Docker volume 上，不要放在 NFS/SMB 等网络共享存储上，否则 WAL 的共享内存与文件锁语义不可靠。

---

## 安全与架构设计原则

- **内存安全与零 `unsafe`**：工作区禁止 `unsafe`、禁用 `unwrap_used` / `mem_forget`，所有外部解析（HTML/XML/Bencode/NFO/音频容器/EBML/MP4）均带严格字节、深度与数量上限。
- **静态加密与最小暴露**：站点 Cookie、下载器密码、媒体服务器密钥、系统敏感设置与 Subsonic 应用密码全部使用独立 `vault_key` 做 AEAD 加密（AAD 绑定表/列/行主键）；密码使用独立 OS 线程池运行 Argon2id 校验，登录限流采用 RAII 守卫防并发突发与断连泄漏。
- **防 SSRF 与路径边界**：外部请求强制公网 DNS Pinning + 禁用重定向与宿主代理；媒体文件与转移整理在 Unix 上采用 `openat(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK)` fd 相对路径打开，阻断软链逃逸、TOCTOU 与 FIFO 阻塞。
- **前端隔离与严格响应头**：内嵌 UI 默认输出严格 CSP（`script-src 'self'`）、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY` 与 `Referrer-Policy: no-referrer`；普通成员视图严格隔离，不挂载管理控件。

### 部署安全提示

- **反向代理**：配置 `OMNIPILOT_TRUSTED_PROXIES`（仅列入实际代理 IP/CIDR）并在代理层设置 `X-Forwarded-For` 与 `X-Forwarded-Proto`，客户端 IP 限流、播放时自动限速与资源 Cookie 的 `Secure` 属性才能准确生效（没有配置可信代理时，经代理的播放都按代理自己的地址判断；配置了但缺少 `X-Forwarded-For` 时不会限速。用公网 IPv6 地址访问算外网，内网 IPv6 地址算局域网）；未受信来源的 `X-Forwarded-*` 会被忽略。单层代理使用 `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;` 和 `proxy_set_header X-Forwarded-Proto $scheme;` 即可；多层可信代理链（如 CDN → Nginx → OmniPilot）须保留外层面向客户端的协议，或让每个可信跳一致地追加协议，避免内层代理用 `$scheme` 覆盖外层 `https`（多 token 链短于可信跳数时按不安全来源 fail-closed 处理）。
- **访问日志**：反向代理访问日志应脱敏 Emby 请求的 `?api_key=` 查询串，或优先让客户端使用 `X-Emby-Token` 请求头，避免密钥落入日志。
- **内置媒体服务**：`OMNIPILOT_EMBY_*`、`OMNIPILOT_SUBSONIC_*`、`OMNIPILOT_ABS_*` 默认全部关闭；如需开启且绑定 `0.0.0.0`，应通过防火墙 / 反向代理限制来源，避免直接暴露到公网。

---

## 仓库结构

| 模块 | 职责 |
| --- | --- |
| `web/` | 官方 Vue 3 + TypeScript + Tailwind CSS 4 Web UI（首屏主 JS < 90 kB gzip） |
| `crates/omni-server` | Axum REST / SSE / 静态 UI 内嵌服务端与多协议启停编排（二进制 `omnipilot`） |
| `crates/omni-core` | 配置、统一错误、事件总线、敏感字段统一脱敏与可信代理边界 |
| `crates/omni-storage` | SQLite WAL 仓储、版本化迁移与 AEAD 凭据保管库 |
| `crates/omni-meta` | 零回溯媒体文件名/标题识别引擎（~227k 标题/秒单核吞吐） |
| `crates/omni-clients` | TMDB / 豆瓣 / 站点解析、qBittorrent / Transmission、CookieCloud 与外部媒体服务器客户端 |
| `crates/omni-engine` | 聚合搜索、SSE 流、确定性评分、种子缓存、整理转移与回滚、目录监控与追更调度 |
| `crates/omni-music` | 纯 Rust 音频标签/封面解析（含容器安全预检）、本地扫描与 MusicBrainz 客户端 |
| `crates/omni-agent` | 原生 MCP Server（Scoped API Key、最小权限、限流、审计与输出脱敏） |
| `crates/omni-plugin` | 内置自动化模块、消息通知渠道与外部 Webhook |
| `crates/omni-emby` | 内置 Emby Direct Play 服务、纯 Rust MKV/MP4 探测、NFO 解析与中立可选 `.strm` |
| `crates/omni-subsonic` | 内置 OpenSubsonic 音乐直出服务（JSON/XML 双格式） |
| `crates/omni-audiobookshelf` | 内置 Audiobookshelf 有声书直出与断点续听服务 |

---

## 开发与验证

```bash
# 前端类型检查与构建
cd web && npm run typecheck && npm run build && cd ..

# 后端格式、Lint 与全量测试（1,200+ 用例）
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 可选：媒体识别吞吐与内存 RSS 基准
cargo test -p omni-meta --release --test throughput -- --nocapture
cargo run --release -p omni-server --example rss_benchmark -- --rounds 6 --warmup-rounds 2
```

---

## 里程碑与归档文档

- [Phase 5：媒体服务器、整理转移、目录监控与订阅调度](docs/milestones/phase-5.md)
- [Phase 4：下载器与「搜・刮・下」闭环](docs/milestones/phase-4.md)
- [PR #5：Route A 核心架构与验收](docs/milestones/pr5-route-a.md)
- [P0：基础安全与存储加固](docs/milestones/p0-hardening.md)

## License

Licensed under [GNU General Public License v3.0](LICENSE).
