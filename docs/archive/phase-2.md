> **Frozen reference（已归档）**：本文档记录 Route A 重构前的 Phase 2 历史实现与旧契约，不代表当前 API；当前实现见 [PR #5 Route A](../milestones/pr5-route-a.md) 与 [README](../../README.md)。

# Phase 2：极致性能媒体识别引擎与 Single-Flight 多源元数据刮削（Fix Round 2 后）

## 范围

本阶段交付三个核心模块：

- **`omni-meta`**：零回溯媒体识别引擎。`LazyLock<Regex>` 线性正则 +
  `aho-corasick` 单遍多关键词扫描；`MetaInfo` 对齐 MoviePilot v3 字段（并附
  `restype` 组合版本别名）；支持 `CustomWordRules` 四类自定义识别词语法
  （屏蔽、替换、`前 <> 后 >> offset`、组合规则），带规则条数/单条长度/匹配次数/
  输出字节硬预算；提供标题与路径两个入口及按需 `RecognitionTrace` / `confidence`。
  非测试代码无 `unwrap`/`expect`，静态正则编译失败直接 panic 暴露。
- **`omni-storage` + `omni-clients`**：新增 `metadata_cache` L2 持久化迁移与按字节有界
  `MetadataCacheRepo`；复用 `reqwest` 客户端（rustls、gzip、brotli、连接池、超时、
  4 MiB 流式响应上限、同源重定向且禁止 HTTPS→HTTP 降级）；有界
  `SingleFlight<K,V>`（RAII Drop Guard，MediaScraper 内以 `Arc<String>` 零克隆
  共享，仅 leader 写 L1/L2）；按数据源 `CircuitBreaker`（epoch + RAII permit，
  连续 5 次网络/5xx → 30s 熔断，半开单探测，4xx 不计失败）；per-source 优先的
  全局/单源并发信号量；TMDB 与豆瓣双源客户端（错误脱敏——除参数名正则外，还按
  实际配置的 `api_key`/`bearer_token` 原始值与 URL 编码形式精确替换；配置 Debug
  脱敏；base_url 校验；豆瓣 ID 纯数字校验）；统一
  `MediaInfo`/`SeasonInfo`/`EpisodeInfo` 领域模型；`MediaScraper` 实现
  L1 moka（byte weigher，值内保存绝对过期时刻）→ L2 SQLite（`get` 返回
  `(payload, expires_at)`）→ SingleFlight → 严格按 `media_source`
  选择 TMDB/豆瓣 → L1/L2 回写；L2 命中回填 L1 时继承剩余 TTL（且校验单条字节上限），
  leader 写 L2 前校验 generation 仍是当前配置。
  默认缓存上限：**L1 1 MiB（weigher 计 key+value+64B 开销）/ 单条 512 KiB；
  L2 256 条 / 单条 payload 512 KiB**，均带 TTL。L1 默认取 1 MiB 而非 8 MiB，
  是因为 8 MiB 在 120 轮唯一标题压测下实测峰值 RSS 22.83 MB，突破 20 MB 门禁；
  1 MiB 下 120 轮实测峰值 18.83 MB，且仍为严格字节有界（可配置）。
- **`omni-server`**：挂载 v3 契约 §1.1 的 7 个 P0 端点，全部 `AuthUser` 鉴权，
  统一 `ApiResponse<T>` 与 422 `ValidationIssue[]`；密钥与自定义 `base_url` 从
  `systemconfig`（走既有缓存）或 `OMNIPILOT_*` 环境变量解析，scraper 相关配置
  在落库前校验、互斥锁串行化“写库 + 失效缓存 + 原子重载 `(state,l1)`”；未配置任何
  外部数据源时纯本地识别仍返回 200 + `meta_info`、`media_info: null`，且不访问
  外部网络。

> 权限说明（M12）：Phase 2 沿用 `AuthUser` 做已认证访问控制；完整细粒度 RBAC /
> operation token 权限随用户权限模块延后，不在本阶段伪装为已实现。

### 新增 REST 端点

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/v1/media/recognize` | 标题/兼容路径识别 + 最佳努力刮削，返回 `RecognizeContext { meta_info, media_info }`；支持 `subtitle`（≤4096B）、`custom_words`（≤16KiB 且 ≤128 行）、重复/逗号分隔 `media_source` |
| `GET /api/v1/media/recognize_file` | 文件路径识别 + 刮削，返回 `RecognizeContext`；支持 `media_source` |
| `GET /api/v1/media/search` | 多源搜索，严格 `type` 枚举与 `media_source` 过滤；带 `X-Total-Count`/`X-Result-Count`/`X-Page`/`X-Page-Size` |
| `GET /api/v1/media/{mediaid}` | 解析 `tmdb:<id>` / `douban:<id>`（或裸 id + `media_source`）返回 `MediaInfo`；`type_name` 非法 422 |
| `GET /api/v1/tmdb/seasons/{tmdbid}` | TMDB 剧集季列表；可选分页（page/count 全省略返回完整列表且无分页头；任一出现才切片并写分页头）；`episode_group` 非空明确 501 |
| `GET /api/v1/tmdb/{tmdbid}/{season}` | TMDB 单季分集列表；同上可选分页；`episode_group` 非空明确 501 |
| `GET /api/v1/douban/{doubanid}` | 豆瓣媒体详情；`type_name` 非法 422 |

配置键：`TMDB_API_KEY`、`TMDB_API_TOKEN`、`TMDB_API_DOMAIN`、`TMDB_LANGUAGE`、
`DOUBAN_API_DOMAIN`、`DOUBAN_ENABLED`；环境变量回退为同名键及
`OMNIPILOT_*` 前缀。`TMDB_API_DOMAIN` 可设为本地 Mock 根地址（如
`http://127.0.0.1:PORT`）；`DOUBAN_ENABLED` 为三态：显式 `false` 强制禁用豆瓣
（即使已配 TMDB 也不得降级请求豆瓣），显式 `true` 启用，未设置时仅在显式配置豆瓣
地址或已配置 TMDB 时启用；**无任何配置时 TMDB/豆瓣全禁用**，不会失败开放到公网豆瓣。

### 统一错误语义（M8）

| 上游/客户端情形 | HTTP 状态 |
| --- | --- |
| `NotFound` / 404 | 404 |
| `NoProvider`（未配置或显式禁用）/ `CircuitOpen` / `Busy` / `Config` | 503 |
| 网络/超时/5xx/响应超限/双源均失败 `ProvidersFailed` | 502 |
| `type=music/collection/person`（Phase 2 未实现） | 501 |
| `episode_group` 非空（Phase 2 未实现 `/tv/episode_group/{id}` 聚合；空串/空白视作缺省） | 501 |
| 参数/类型/长度/非法 `media_source`/非法 `type_name` | 422 `ValidationIssue[]` |

`/media/search` 不再把上游故障伪装为 `200 []`；`/douban/{id}` 与
`/media/douban:{id}` 共用同一 scraper 与错误映射，`NotFound`/`NoProvider`/5xx
语义一致。识别端点仍保持“本地 `meta_info` 必返回、刮削失败 `media_info: null`”
的最佳努力语义（无外部 Key 时 200 正常返回）。

## 实测数据

> 以下数据在本机 macOS arm64、release 构建（`thin` LTO、`codegen-units=1`、
> `panic=abort`）、单进程下实跑采集；RSS 脚本见
> `scripts/phase2_rss.py`（已用后台线程排空子进程 stdout/stderr，避免管道写满）。

| 指标 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过（零差异） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **261 passed, 0 failed, 0 ignored** |
| 黄金 `titles-*` 核心字段准确率 | **975/975 = 100.00%**（81 条；含 `part`/`media_source`/`media_id`，精确断言 `matched == asserted`） |
| 黄金 `tags-*` 字段准确率 | **459/459 = 100.00%**（83 条，含 32 条 `is_anime` 断言，精确断言） |
| `omni-meta` release 单核吞吐 | **204,323 条/秒**（200,000 次解析，0.9788s；高于 50,000 门禁） |
| release 二进制大小 | 7.4 MB（`target/release/omnipilot`） |
| release 稳态 RSS（默认脚本：40 轮预热 + 6 轮采样，每轮 120 请求） | **19,584 KB ≈ 19.12 MB** 峰值；采样 19584→19584 KB，round 1→last **0 KB** 增长 |
| 长稳压测（冷启动 120 轮 × 120 请求，唯一标题） | 峰值 **19,248 KB ≈ 18.80 MB**，填充期约 17.9→19.25 MB 后进入平台期（L1 1 MiB / L2 256 条有界缓存填满） |

### 黄金语料与吞吐

- `crates/omni-meta/tests/golden_recognition.rs` 真实执行 `recognize_title` /
  `recognize_path`，覆盖 `titles-*` 81 条（含 9 条路径）与 `tags-*` 83 条。
  核心断言字段：`type`、`cn_name`、`en_name`、`name`、`year`、`part`、`season`、
  `episode`、`restype`、`pix`、`video_codec`、`audio_codec`、`fps`，以及本轮纳入的
  `media_source`、`media_id`。门禁为精确 100%（无 95% 放水），最终
  **titles 975/975、tags 459/459**。
- `crates/omni-meta/tests/recognition_regressions.rs` 覆盖路径父目录季/年份/
  `tmdb`/`bangumi`/`anilist` ID 合并、Windows 分隔符、自定义词替换/屏蔽/
  集偏移/组合规则/反向引用/算术偏移、动漫识别、trace 可选性、畸形输入、
  120k 字符病态输入线性耗时、有界列表、编译规则缓存淘汰、C1 放大预算、
  空匹配规则拒绝、128 条/512B 规则上限、`(?:.*b|a) => x` 长输入、`教父 II`
  罗马数字、`Movie DV 2024 1080p`（`en_name == "Movie"`、`resource_effect == "DV"`）、
  单 token `II` flush、倒序范围不产生负数/反向集数。
- `crates/omni-meta/tests/throughput.rs` 使用夹具中 304 条真实非路径标题，预热后
  在 release 下解析 200,000 次，实测 **204,323 条/秒**（单核），高于
  50,000 条/秒门禁；debug 构建不执行吞吐断言。
- 静态正则：`rx()` 编译失败直接 panic；四个模块均新增 `all_static_regexes_compile`
  单测强制所有 `LazyLock` 正则求值；`RE_ROMAN` 限定合理影视续集罗马数字
  `I..=X`（不再匹配 `DV`/`DL`/`DD`/`DC` 等缩写），并在判定罗马数字前排除资源/
  特效词；`教父 II 1972 1080p` 保留 `教父 II`，`Movie DV 2024 1080p` 保留
  `resource_effect = "DV"`。

### Fix Round 2 红队修复对照

| 项 | 修复与回归证据 |
| --- | --- |
| **DV 被 `RE_ROMAN` 误识别** | `RE_ROMAN` 收窄为 `I..=X` 并在判定前排除资源/特效词，`DV` 不再进入罗马数字分支；`parse_video` 结束时 flush `pending_name`（跳过已识别为年份的 token，避免 `2024` 变英文名）；`Movie DV 2024 1080p` 断言 `en_name == "Movie"`、`resource_effect == "DV"`、`year == "2024"`，单 token `II` 断言 `en_name == "Ii"`；黄金集仍 **975/975 + 459/459** |
| **`episode_group` 静默忽略** | `PageQuery` 新增 `episode_group: Option<String>`；`seasons` 与 `season_episodes` 在访问上游/分页前检查，非空（trim 后）明确返回 `501 Not Implemented`，空串/空白视作缺省；`tmdb_optional_pagination_contract` 覆盖两端口非空 501 与空值 200，本文件登记该限制 |
| **L2 剩余 TTL / entry-cap / generation** | `MetadataCacheRepo::get` 返回 `Option<(String, i64)>`（payload, expires_at unix 秒）；`MediaScraper` L2 命中先校验 `payload.len() <= l1_max_entry_bytes` 且剩余 TTL > 0，L1 条目保存绝对 `Instant` 过期时刻（`L1Entry`），回填继承剩余寿命；leader 写 L2 前调用 `is_generation_current(generation)`，配置更新后旧 flight 跳过 L2/L1 写入；新增 `l2_hit_inherits_remaining_ttl_into_l1`、`oversized_l2_payload_is_returned_but_not_backfilled_into_l1`、`stale_generation_leader_skips_l2_write` |
| **精确凭据脱敏** | `redact_known_secrets` 按实际配置的 `api_key`/`bearer_token` 原始值、URL 编码值及 `%XX` 大小写/全小写变体做精确替换；`TmdbClient` 对 HTTP 结果统一套用；新增 `configured_secrets_are_redacted_even_without_parameter_name` 与 `redacts_exact_configured_secrets_including_url_encoded_forms` |
| **`custom_words` 行数** | `parse_custom_words` 改用 `.lines().count()`；128 行带尾换行不再被误判 129；`media_source_filter_search_type_and_request_limits` 增加 128 行尾换行 200 回归 |
| **URL scheme 大小写** | `normalize_base_url` 对 scheme 做大小写不敏感识别并归一化为小写，`HTTP://`/`HTTPS://` 可用；`base_url_scheme_is_case_insensitive` 覆盖 |
| **注释过时** | `ScraperConfig.l2_max_entries` 注释由默认 512 修正为默认 256 |

### Fix Round 1 红队修复对照

| 项 | 修复与回归证据 |
| --- | --- |
| **C1 自定义词指数放大 OOM** | `CustomWordRules` 限制 128 条规则、单条 512B、空匹配替换拒绝、单规则 256 次/累计 1024 次匹配、输出预算 `max(input*4,8192)` 且硬顶 32 KiB；移除无界 `replace_all`；HTTP `subtitle`≤4096B、`custom_words`≤16KiB/128 行否则 422；回归 `custom_word_budget_stops_amplification`、`custom_word_empty_match_patterns_are_rejected`、`custom_word_rule_count_and_length_are_bounded`、`alternating_long_pattern_stays_bounded_and_fast` |
| **M1 熔断 epoch/RAII** | `CircuitBreaker` 维护递增 epoch；`CircuitPermit` 携带 epoch+is_probe+resolved，Drop 释放半开探测槽；过期 permit 结算被忽略，半开仅接受当前 probe；单测覆盖 stale success 不能关闭已打开熔断、stale failure 不延长窗口、half-open 非探测/过期结算忽略、probe Drop 释放槽位 |
| **M2 密钥泄露** | `ClientError::from_reqwest` 使用 `without_url()` + 文本凭据二次脱敏；`TmdbConfig`/`DoubanConfig`/`ScraperConfig` 手写脱敏 Debug；cache_key 日志清洗 CR/LF；`hardening.rs` 验证 closed-port 错误、mock 500 回显错误、Debug 输出均不含 `SECRET_TMDB_KEY`/token |
| **M3 按字节有界内存** | L1 moka byte weigher（key+value+64B）+ `l1_max_bytes`（默认 1 MiB）+ `l1_max_entry_bytes`（512 KiB）；超限响应不写 L1/L2；SingleFlight 以 `Arc<String>` 零克隆共享，仅 leader 写 L2/L1，generation 防止旧 flight 覆写新 L1；L2 单条 payload 512 KiB、`updated_at` 毫秒、淘汰排除当前 key、过期删除条件化；测试 `l1_weigher_evicts_over_byte_capacity`、`oversized_payload_is_not_cached_in_l1_or_l2`、`concurrent_searches_write_cache_once_from_leader_only`（32 并发 SQLite 写触发器计数=1）、`fresh_key_is_not_evicted_by_its_own_write`、`stale_get_does_not_delete_refreshed_row` |
| **M4 性能/线性** | `replace_digits` 改 ASCII 数字扫描（循环内零 Regex 编译），offset/替换全部有步数/匹配预算；`init_name` 预计算小写并 `String::push_str`；回归 `alternating_long_pattern_stays_bounded_and_fast` |
| **M5 季/集分页契约** | `tmdb.rs` 可选分页：全省略完整列表且无分页头；任一出现默认 page=1/count=50 并写四个分页头；page=0/count=0/count=201 返回 422；`tmdb_optional_pagination_contract` 覆盖两端口 |
| **M6 `media_source` 生效** | `recognize`/`recognize_file`/`search` 从原始 query 解析重复/逗号分隔的 `media_source`（tmdb/douban，非法 422）；`MediaSources` 贯穿 `MediaScraper::search_with_sources`/`recognize_media_with_sources`，严格不调用未选中源；缓存键包含来源选择；`media_source_filter_search_type_and_request_limits` + `hardening.rs` 24 项测试 |
| **M7 `/media/search` type** | 严格枚举 `media/movie/tv/music/collection/person`，非法 422；`music/collection/person` 明确返回 501，不静默当普通媒体 |
| **M8 统一错误语义** | 404/503/502/501/422 映射表见上；`/media/search` 上游故障不再 `200 []`；`/douban/{id}` 与 `/media/douban:{id}` 共用映射；`error_semantics_douban_consistency_and_disabled_fallback` 覆盖 NotFound/5xx/NoProvider 与显式禁用 |
| **M9 热重载原子** | 默认配置全禁用；`DOUBAN_ENABLED` 三态（显式 false 强制禁用）；`set_setting` 落库前校验类型/URL，非法 422 不写脏数据；`scraper_config_lock` 串行化写库+失效缓存+重载；`update_config` 在单写锁内原子替换 `(state,l1,generation)`，凭据/域名/语言/开关变化重建 L1；`scraper_setting_validation_and_hot_reload`、`update_config_swaps_l1_and_generation_atomically`、`l1_rebuild_only_on_relevant_config_changes` |
| **M10 100% 黄金门禁** | `golden_recognition.rs` `check_core` 纳入 `part`/`media_source`/`media_id`；titles/tags 均断言 `matched == asserted`；结果 975/975、459/459 |
| **M11 `looks_like_path`** | 仅“含 `/` 或 `\`、不含 `://`、末尾命中已知媒体/音频扩展名”才走路径识别；`title_slash_titles_are_not_misclassified_as_paths` 覆盖 `Face/Off`、`Fate/stay night`、`AC/DC` 与真实路径/URL |
| **M12 文档/脚本** | 本文件登记 AuthUser/RBAC 延后、错误语义、缓存容量取舍与配置面；`scripts/phase2_rss.py` 用后台线程排空子进程 stdout/stderr 并保留末尾诊断 |

### Single-Flight / 缓存 / 熔断 / 响应上限 / 传输

- **SingleFlight**：32 并发同 key 仅 1 次 loader；leader 取消/panic 清理后重跑、
  waiter 接任 leader、错误共享、表满绕过（不泄漏）；MediaScraper 内 32 并发搜索
  只产生 1 次网络请求与 1 次 L2 写入（SQLite 触发器计数）。
- **L1/L2 缓存**：L1 命中零网络、新实例重启命中 L2、TTL 过期重取、L2 写入
  软上限淘汰、单条 payload 超限拒绝、条件过期删除、L1 字节 weigher 淘汰。
- **断路器**：5 次失败打开、29s/30s 状态迁移、半开仅 1 探测、成功关闭/失败重开、
  4xx 不打开；本轮新增 epoch/过期 permit 并发回归。
- **4 MiB 响应上限**：Content-Length 预拒绝、无 Content-Length 分块流超限中止、
  恰好 4 MiB 成功、超限响应不入缓存。
- **传输加固**：per-source 信号量先于 global，TMDB 饱和不阻塞豆瓣（`tmdb_saturation_does_not_block_douban`）；
  `ProviderKind` 固定枚举避免任意 provider 字符串增长；base_url 拒绝
  userinfo/query/fragment；重定向同 host 且禁止 HTTPS→HTTP 降级
  （`same_origin_redirect_is_followed`、`cross_host_redirect_is_rejected`）；
  豆瓣客户端层 ID 纯数字校验（`douban_rejects_path_injection_ids_without_network`）。

## 配置面与生产差异（green 的边界）

本次改动存在配置/网络面，以下差异未被测试夹具完全覆盖，保持为未知，不将 green
扩大为生产语义证明：

| 轴 | 测试夹具 | 生产默认 / 未覆盖 |
| --- | --- | --- |
| 传输 | loopback 明文 HTTP Mock（`127.0.0.1`） | HTTPS + rustls/webpki-roots、真实 DNS/代理/反代、gzip/brotli 压缩响应、HTTPS 重定向；未访问真实 TMDB/豆瓣 |
| 超时 | 客户端测试请求超时 5s；服务端配置 8s | `HttpClient` 默认请求 30s / 连接 10s；`TmdbConfig`/`DoubanConfig` 默认 15s；信号量等待不计入单请求超时 |
| 并发 | 客户端测试 4/2、8/1、2/1 等小值 | 全局 16 / 单源 8；RSS 脚本走默认值 |
| 缓存 | 测试 TTL 60s/1s、容量小值；RSS 走默认 24h | 默认 TTL 24h；L1 1 MiB（单条 512 KiB）；L2 256 条（单条 512 KiB）；L2 过期以秒级，`updated_at` 毫秒；同秒并列按 cache_key 排序 |
| 断路器 | `tokio::time::pause` 推进 30s | 真实墙钟 30s；重建客户端/热重载会重置断路器 |
| 数据源凭据 | 本地 Mock 任意假 Key | 真实 TMDB v3/v4 与豆瓣 frodo 接口鉴权/频控/返回变化未验证；豆瓣仅带 UA/Referer，无 key 字段 |
| 重定向 | 同 host（忽略端口）比较，跨 host 拒绝 | 同 host 不同端口重定向按设计放行；真实 TLS 降级路径仅 helper 单测 |
| 识别语料 | 上游夹具 81 titles + 83 tags + 回归集 | 不保证覆盖上游 407 条全部扩展入口（`content_variant`/完整 `snapshot` 等）；`resource_type` 与 `restype` 均为组合版 |
| 平台/构建 | macOS arm64 release，thin LTO | 其他架构/分配器/系统页缓存下 RSS 与吞吐可能不同；`omni-meta` 识别本身无运行时配置面 |

## 已知边界

- `omni-meta` 的 `MetaInfo` 额外包含 `restype: String`；`resource_type` 与
  `restype` 存组合版（如 `UHD BluRay DoVi`），`resource_effect` 单独保留
  （如 `DoVi`）。JSON 中 `media_type` 序列化为 `"type"`，并接受 `media_type`
  别名反序列化。
- `omni-clients` 的 SingleFlight 在 in-flight 表满（默认 1024）时让新 key 直接
  执行 loader，不合入表中，避免阻塞或泄漏；等待者遇 leader 取消/通道关闭时重试。
- 上游 407 条夹具中的非核心扩展入口（如 `content_variant`、完整 `snapshot` 语义）
  未强行 1:1 复刻 Python 历史实现；Rust 引擎按结构化标签扫描 + 线性规则实现。
- 搜索 `count > 20` 时仅按请求页向 TMDB 取一页后截断，不做多页扇出补足。
- `episode_group` 查询参数在 Phase 2 未实现：非空明确返回 501；空串/空白视作缺省。
- Phase 2 端点使用 `AuthUser` 已认证校验；细粒度 operation token/RBAC 延后。
- 当前分支 `feat/m2-meta-scrape`，未推送远程。
