# P0 地基加固 — 资源上限、凭据撤销与边界收敛

**分支**：`fix/p0-hardening`  
**基线**：`main`（`d6526e3`）  
**提交身份**：`tuoro`

本里程碑不新增业务端点，只收敛 P0 地基上的资源放大、凭据生命周期与边界处理问题：保持 `new_current_thread` 运行时、`unsafe_code = "forbid"`、`clippy::mem_forget = "deny"`、`unwrap_used = "deny"` 与 RSS 预算不变。

## 1. 资源放大与拒绝服务面

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| C-1 | `site_indexer::raw_has_page_href` 改为单遍、标签/属性感知的 O(n) 扫描：跳过属性值，不把其他属性值内的 `href=` 或 `data-href` 当作翻页链接 | 1 MiB 恶意重复 `href=` 解析线性耗时且不误判；属性值内伪 `href` 不触发翻页 |
| C-2 | `redact_secrets_in_text` 改为单遍扫描（首字节过滤 + 不重复回扫）；`redact_exact_secrets` 忽略长度 < 4 的密钥；HTTP 错误消息先在 64 KiB UTF-8 前缀窗口内完成精确/通用脱敏，再截断到 256 字符 | 4 MiB 重复 `token=` 线性脱敏；跨 256 字符截断边界的 TMDB/CookieCloud 密钥不泄露；UTF-8 边界与数字串不误伤 |
| C-3 | 规则正则使用 `RegexBuilder` 限制 `size_limit`/`dfa_size_limit`（64 KiB）；自定义词规则总字节预算 16 KiB；新增 `try_compile`；`/media/recognize` 与 `/media/recognize-path` 将编译与识别移入 `spawn_blocking`，自定义词编译失败返回 422，识别并发信号量上限 8（满则 429） | 指数回溯规则快速 422；超长自定义词总量拒绝；并发识别有界 |
| m-2 | 季/集编号范围限制为 `MAX_SEASON=10_000`、`MAX_EPISODE=100_000`，范围展开使用饱和/受检运算，过滤越界结果，避免极端数字溢出或 panic | 极端季/集号与范围输入不 panic、不溢出 |
| m-11/m-12 | 站点限流参数钳制（`limit_interval ≤ 86400`、`limit_count ≤ 3600`、`limit_seconds` 等），`Instant` 运算全部受检；限流预约改为 `RateReservation`，仅在真正发送站点请求前 `commit`，取消/失败时 Drop 退还时间戳与 `last_started` | 取消预约退还配额与最小间隔；极端限流参数不溢出 |
| m-10 | 单用户 SSE 并发槽位上限 4（全局槽位仍为 16），超限返回 429；槽位随流结束/取消释放 | 单用户占满 4 路后第 5 路 429，另一用户仍可建立流；释放后恢复 |

## 2. 认证、会话与输入边界

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| M-1 | 新增迁移 `0006_p0_hardening.sql`：`users.token_version`。`TokenClaims` 携带 `tv` 并在每次鉴权比对；改密、改用户名、停用/启用、升降权与 logout 均原子递增 `token_version`（仅值实际变化时递增，`i64::MAX` 饱和）；API 序列化不暴露该字段 | 改密后旧 Bearer/Cookie 401；logout 后旧凭据 401；停用再启用、改名再改回、提权后旧 token 均不复活；重新登录可用 |
| M-2 | 登录限流移除跨 Argon2 的分片锁；单 `Mutex` 维护用户名与 IP 失败表（有界、TTL、优先驱逐未锁定项）；同一 IP 大量不同用户名失败（30 次/5 分钟窗口）触发 IP 锁定并指数退避（60s–900s），不阻塞其他 IP；Argon2 等待队列上限 16、等待超时 2s，超限返回 429；登录口令长度上限 128，超限在 Argon2 前快速 401；初始化管理员用户名复用统一校验（拒绝控制字符等） | 超长口令快速 401；IP 洪泛全部 429 且另一 IP 合法登录 200；初始化控制字符用户名 422；限流表有界与驱逐单测；Argon2 等待队列溢出 429 单测 |
| m-1 | 站点路径模板中 `{keyword}`/`{cat}`/`{mtype}` 出现在 `?`/`#` 之前时，拒绝 `.`、`..`、`/`、`\` 及其百分号编码，防止路径穿越 | 点段与分隔符编码全部拒绝 |
| m-9 | 站点 PATCH、DELETE、批量优先级更新、set_cookie 成功后调用 `HttpClient::evict_site` 驱逐该站点缓存的限流/控制状态 | 四种变更后 `SiteControlRegistry` 对应状态被清空 |

## 3. 凭据脱敏与缓存隔离

| 编号 | 修复内容 | 回归覆盖 |
|---|---|---|
| M-3 | `HttpClient` 的 `get_json`/`get_bytes`/`get_bytes_global`/`send_get_bytes` 接收调用方密钥列表，在截断前对完整错误体窗口做精确脱敏；TMDB、CookieCloud、豆瓣、下载器调用点传入各自凭据 | TMDB 与 CookieCloud 500 响应中跨截断边界的密钥在 Display/Debug 均不泄露且出现 `[REDACTED]` |
| M-4 | 站点 URL 密钥收集改为键感知：仅敏感键（token/key/secret/auth/sign/cookie/session/uid 等）或足够长且非纯数字的查询值登记为精确密钥，跳过 `page`/`search`/`q`/`keyword`/`cat`/`sort`/`order`/`type`/`limit`/`offset`/`start`/`count` 等非凭据字段；精确脱敏最短长度 4 | 非凭据搜索词不登记为密钥；短值与非敏感字段不脱敏；路径内嵌凭据仍被登记 |
| M-5 | TMDB 凭据指纹（`api_key`+bearer 的 SHA-256 前 8 字节）纳入全部 TMDB 缓存键；豆瓣搜索缓存键纳入请求 `kind`；TMDB 与豆瓣搜索结果均按请求的电影/剧集类型过滤；缓存键版本升级为 `v3` | 轮换 TMDB 密钥后不复用旧 L2 且返回新密钥数据，重启后新密钥 L2 可命中；豆瓣 movie/tv 搜索请求上游两次且结果类型互不串扰 |

## 4. 验证记录

- `cargo fmt --all -- --check`：通过。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过。
- `cargo test --workspace`：**587 passed, 0 failed**（35 个测试目标：29 个测试二进制 + 6 个 doc-test 目标，含新增 `p0_hardening` 集成测试）。
- `python3 scripts/rss_benchmark.py --rounds 6 --warmup-rounds 2`（最终代码实测）：
  - 稳态峰值 **26.00 MB**（26624 KB，≤ 26 MB）；
  - 稳态首末增长 **1024 KB**（< 2 MB）；
  - 运行期采样峰值 **26.22 MB**（26848 KB，≤ 29 MB）；
  - 恶意轮结束 RSS **26.25 MB**（26880 KB）；
  - 结论：`PASS: steady and peak RSS within budget`。
  - 多次独立运行观测区间：稳态峰值 24.36–26.00 MB、增长 240–1216 KB、运行期峰值 24.92–26.28 MB、恶意轮结束 24.94–26.28 MB，均满足预算。

## 5. 残余风险与未验证面

- 时间类断言（1 MiB 扫描、4 MiB 脱敏、正则拒绝、超长口令、IP 洪泛）在 debug 测试构建下通过，绝对耗时受机器负载影响；断言阈值留有较大余量，但 CI 极慢环境仍可能波动。
- 外部 TMDB/豆瓣/CookieCloud 均以本地 Mock 验证错误体与缓存键契约，未做真实上游联调；真实上游的响应差异仍属未验证面。
- IP 限流表上限 1024、用户名限流表上限 4096，超出后按 TTL/未锁定优先驱逐；极端分布式源地址洪泛下仍依赖上游反向代理与连接层限流。
- SSE 单用户配额与全局配额均按进程内计数，多实例部署时各实例独立计数。
- RSS 数值依赖平台、分配器与测量时点，同版本多次运行存在约 1–2 MB 级波动；文档记录最终代码的一次实测与多次观测区间，运行时仍保持 `new_current_thread`。
