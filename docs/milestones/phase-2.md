# Phase 2：极致性能媒体识别引擎与 Single-Flight 多源元数据刮削

## 范围

本阶段交付三个核心模块：

- **`mp-meta`**：零回溯媒体识别引擎。`LazyLock<Regex>` 线性正则 +
  `aho-corasick` 单遍多关键词扫描；`MetaInfo` 对齐 MoviePilot v3 字段（并附
  `restype` 组合版本别名）；支持 `CustomWordRules` 四类自定义识别词语法
  （屏蔽、替换、`前 <> 后 >> offset`、组合规则）；提供标题与路径两个入口及按需
  `RecognitionTrace` / `confidence`。非测试代码无 `unwrap`/`expect`。
- **`mp-storage` + `mp-clients`**：新增 `metadata_cache` L2 持久化迁移与有界
  `MetadataCacheRepo`；复用 `reqwest` 客户端（rustls、gzip、brotli、连接池、超时、
  4 MiB 流式响应上限）；有界 `SingleFlight<K,V>`（RAII Drop Guard）；按数据源
  `CircuitBreaker`（连续 5 次网络/5xx → 30s 熔断，半开单探测，4xx 不计失败）；
  全局/单源并发信号量；TMDB 与豆瓣双源客户端；统一
  `MediaInfo`/`SeasonInfo`/`EpisodeInfo` 领域模型；`MediaScraper` 实现
  L1 moka → L2 SQLite → SingleFlight → TMDB → 豆瓣降级 → L1/L2 回写。
  默认缓存容量收紧为 **L1 256 条 / L2 512 条**（均带 TTL），确保压测稳态 RSS
  留出余量。
- **`mp-server`**：挂载 v3 契约 §1.1 的 7 个 P0 端点，全部 `AuthUser` 鉴权，
  统一 `ApiResponse<T>` 与 422 `ValidationIssue[]`；密钥与自定义 `base_url` 从
  `systemconfig`（走既有缓存）或 `OMNIPILOT_*` 环境变量解析，修改相关配置后热重载；
  未配置任何外部数据源时纯本地识别仍返回 200 + `meta_info`、`media_info: null`，
  且不访问外部网络。

### 新增 REST 端点

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/v1/media/recognize` | 标题/兼容路径识别 + 最佳努力刮削，返回 `RecognizeContext { meta_info, media_info }` |
| `GET /api/v1/media/recognize_file` | 文件路径识别 + 刮削，返回 `RecognizeContext` |
| `GET /api/v1/media/search` | 多源搜索，带 `X-Total-Count`/`X-Result-Count`/`X-Page`/`X-Page-Size` |
| `GET /api/v1/media/{mediaid}` | 解析 `tmdb:<id>` / `douban:<id>`（或裸 id + `media_source`）返回 `MediaInfo` |
| `GET /api/v1/tmdb/seasons/{tmdbid}` | TMDB 剧集季列表 |
| `GET /api/v1/tmdb/{tmdbid}/{season}` | TMDB 单季分集列表 |
| `GET /api/v1/douban/{doubanid}` | 豆瓣媒体详情 |

配置键：`TMDB_API_KEY`、`TMDB_API_TOKEN`、`TMDB_API_DOMAIN`、`TMDB_LANGUAGE`、
`DOUBAN_API_DOMAIN`、`DOUBAN_ENABLED`；环境变量回退为同名键及
`OMNIPILOT_*` 前缀。`TMDB_API_DOMAIN` 可设为本地 Mock 根地址（如
`http://127.0.0.1:PORT`）；仅当显式配置豆瓣地址、配置了 TMDB，或显式
`DOUBAN_ENABLED=true` 时才启用豆瓣，避免纯本地识别触发外网超时。

## 实测数据

> 以下数据在本机 macOS arm64、release 构建（`thin` LTO、`codegen-units=1`、
> `panic=abort`）、单进程下实跑采集；RSS 脚本见
> `scripts/phase2_rss.py`。

| 指标 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过（零差异） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **193 passed, 0 failed, 0 ignored** |
| 黄金 `titles-*` 核心字段准确率 | **880/880 = 100.00%**（81 条，全部字段） |
| 黄金 `tags-*` 字段准确率 | **459/459 = 100.00%**（83 条，含 32 条 `is_anime` 断言） |
| `mp-meta` release 单核吞吐 | **198,669 条/秒**（200,000 次解析，1.0067s；多轮实测 198,669–200,050 条/秒） |
| release 二进制大小 | 7.3 MB（`target/release/omnipilot`） |
| release 二进制稳态 RSS | **19,376 KB ≈ 18.92 MB**（8 轮采样，每轮 120 请求；峰值 ≤ 20 MB） |
| 多轮 RSS 趋势 | 8 轮采样 19360 → 19376 KB，round 1→last **+16 KB**（平台期分配器抖动）；另一次 8 轮采样全程 19232 KB、0 KB 增长 |

### 黄金语料与吞吐

- `crates/mp-meta/tests/golden_recognition.rs` 真实执行 `recognize_title` /
  `recognize_path`，覆盖 `titles-*` 81 条（含 9 条路径）与 `tags-*` 83 条。
  核心断言字段：`type`、`cn_name`、`en_name`、`name`、`year`、`part`、`season`、
  `episode`、`restype`、`pix`、`video_codec`、`audio_codec`、`fps`。
  `titles-*` 最终 880/880 字段命中；早期 9 条边缘 miss（如 `H 265` 拆分、
  `2Audio` 误判、`AC3` 边界、`全8集` 误判、`十二猴子` 年份、目录季泄漏等）均以
  通用规则修复，未按 case ID 或整条输入硬编码。
- `crates/mp-meta/tests/recognition_regressions.rs` 覆盖路径父目录季/年份/
  `tmdb`/`bangumi`/`anilist` ID 合并、Windows 分隔符、自定义词替换/屏蔽/
  集偏移/组合规则/反向引用/算术偏移、动漫识别、trace 可选性、畸形输入、
  120k 字符病态输入线性耗时、有界列表与编译规则缓存淘汰。
- `crates/mp-meta/tests/throughput.rs` 使用夹具中 304 条真实非路径标题，预热后
  在 release 下解析 200,000 次，最近一轮实测 **198,669 条/秒**（多轮 198,669–200,050
  条/秒，单核），远高于
  50,000 条/秒门禁；debug 构建不执行吞吐断言。

### Single-Flight / 缓存 / 熔断 / 响应上限

- **SingleFlight**：`singleflight::tests::thirty_two_concurrent_callers_execute_loader_once`
  证明 32 并发同 key 仅执行 1 次 loader；另有 leader 取消/panic 清理后重跑、
  waiter 接任 leader、错误共享、表满绕过（不泄漏）测试。
- **L1/L2 缓存**：`scraper_cache.rs` 覆盖首次网络、二次 L1 命中零网络、
  新建 scraper 实例后 L2 重启命中零网络、TTL 过期重取、32 并发搜索仅 1 次
  网络请求、详情/季/分集缓存。
- **断路器**：`circuit.rs` 单测覆盖连续 5 次失败打开、打开期间拒绝、29s 仍
  打开/30s 半开、半开仅 1 个探测、探测成功关闭、探测失败重开、探测许可 Drop
  释放、成功清零失败计数；`tmdb_client.rs` 验证 5×500 打开而 6×404 不打开。
- **4 MiB 响应上限**：`http_limits.rs` 验证 `Content-Length > 4 MiB` 预拒绝、
  无 Content-Length 的分块流累计超限中止、恰好 4 MiB 与略小于 4 MiB 成功。
- **多源回退**：`scraper_cache.rs` 验证 TMDB 5xx/空结果自动回退豆瓣、双源失败
  返回 `ProvidersFailed`、无数据源不发网络；`mp-server/tests/media_api.rs` 通过
  真实 TCP Mock TMDB/豆瓣端到端验证 7 个 REST 端点、鉴权、分页头、热重载、
  TMDB 5xx → 豆瓣回退、422 校验与无 Key 纯识别。

### 稳态 RSS 压测

- 命令：`python3 scripts/phase2_rss.py --binary target/release/omnipilot --warmup-rounds 20 --rounds 8 --requests-per-round 120`
- 流程：启动 release `omnipilot` 二进制，使用临时数据目录；启动本地 Mock
  TMDB/豆瓣 HTTP 服务，经 `OMNIPILOT_*` 环境变量注入；初始化管理员并登录；
  20 轮预热填满有界 L1/L2 后连续采样 8 轮，每轮 120 次混合请求
  （`recognize`、`recognize_file`、`search`、`media/tmdb:1396`、`tmdb/1396/1`、
  `douban/1292052`）。
- 结果（末次采样）：8 轮为 19360、19360、19376、19376、19376、19376、19376、
  19376 KB，峰值 **18.92 MB ≤ 20 MB**，round 1→last 仅 **+16 KB**（平台期
  分配器抖动；前一次同参数采样 8 轮恒为 19,232 KB / 18.78 MB、0 KB 增长）。
  未预热 40 轮对照中，RSS 在缓存填充期间上升，约第 19 轮后稳定在 19,376 KB
  （18.92 MB）平台期并持续 22 轮不增长，说明增长来自有界缓存填充而非泄漏。

## 配置面与生产差异（green 的边界）

本次改动存在配置/网络面，以下差异未被测试夹具完全覆盖，保持为未知，不将 green
扩大为生产语义证明：

| 轴 | 测试夹具 | 生产默认 / 未覆盖 |
| --- | --- | --- |
| 传输 | loopback 明文 HTTP Mock（`127.0.0.1`） | HTTPS + rustls/webpki-roots、真实代理/反代、gzip/brotli 压缩响应、重定向上限 5；未访问真实 TMDB/豆瓣 |
| 超时 | 客户端测试请求超时 5s；服务端配置 8s | `HttpClient` 默认请求 30s / 连接 10s；`TmdbConfig`/`DoubanConfig` 默认 15s；信号量等待不计入单请求超时 |
| 并发 | 客户端测试 4/2、8/1 等小值 | 全局 16 / 单源 8；RSS 脚本走默认值 |
| 缓存 TTL/容量 | 缓存测试 TTL 60s/1s、容量 64；RSS 脚本默认 TTL 24h、L1 256/L2 512 | 默认 TTL 24h、L1 256、L2 512；L2 清理以秒级 `updated_at` 淘汰，同秒并列按 cache_key 排序 |
| 断路器 | `tokio::time::pause` 推进 30s | 真实墙钟 30s；重建客户端（含热重载）会重置断路器 |
| 数据源凭据 | 本地 Mock 任意假 Key | 真实 TMDB v3/v4 与豆瓣 frodo 接口鉴权/频控/返回变化未验证；豆瓣仅带 UA/Referer，无 key 字段 |
| 识别语料 | 上游夹具 81 titles + 83 tags + 回归集 | 不保证覆盖上游 407 条全部扩展入口（`content_variant`/完整 `snapshot` 等）；`resource_type` 与 `restype` 均为组合版（`resource_type + resource_effect`） |
| 平台/构建 | macOS arm64 release，thin LTO | 其他架构/分配器/系统页缓存下 RSS 与吞吐可能不同；`mp-meta` 识别本身无运行时配置面 |

## 已知边界

- `mp-meta` 的 `MetaInfo` 额外包含 `restype: String`；`resource_type` 与
  `restype` 存组合版（如 `UHD BluRay DoVi`），`resource_effect` 单独保留
  （如 `DoVi`）。JSON 中 `media_type` 序列化为 `"type"`，并接受 `media_type`
  别名反序列化。
- `mp-clients` 的 SingleFlight 在 in-flight 表满（默认 1024）时让新 key 直接
  执行 loader，不合入表中，避免阻塞或泄漏；等待者遇 leader 取消/通道关闭时重试。
- 上游 407 条夹具中的非核心扩展入口（如 `content_variant`、完整 `snapshot` 语义）
  未强行 1:1 复刻 Python 历史实现；Rust 引擎按结构化标签扫描 + 线性规则实现。
- 搜索 `count > 20` 时仅按请求页向 TMDB 取一页后截断，不做多页扇出补足。
- 当前分支 `feat/m2-meta-scrape`，未推送远程。
