> **Frozen reference（已归档）**：本文档记录 Route A 重构前的 Phase 1 历史实现与旧契约，不代表当前 API；当前实现见 [PR #5 Route A](../milestones/pr5-route-a.md) 与 [README](../../README.md)。

# Phase 1：最小核心 API（Fix Round 1 后）

## 范围

Phase 1 交付可启动、可鉴权的 OmniPilot 最小核心服务，保持与上游 MoviePilot v3
`/api/v1` 契约对齐的最小端点集合。用户口径的 12 条端点按 method+path 展开为
13 个（`GET`/`POST /system/setting/{key}` 合并计为 1 条端点组）：

| 方法与路径 | 说明 |
| --- | --- |
| `GET /health/live` | 存活检查，返回 `{"status":"alive"}` |
| `GET /health/ready` | 就绪检查，正常 `{"status":"ready"}`；数据库不可用时 `503 {"status":"not_ready"}` |
| `GET /api/v1/login/initialization` | 查询是否已初始化 |
| `POST /api/v1/login/initialization` | 原子创建首个激活超级管理员并写入 `API_TOKEN` |
| `POST /api/v1/login/access-token` | 表单登录，返回 Bearer JWT 并设置 `MoviePilot` 资源 Cookie |
| `GET /api/v1/user/` | 用户列表，支持 `page`/`count` 与 `X-Total-Count` 等分页头 |
| `POST /api/v1/user/` | 创建用户（密码策略、禁止 `is_otp=true`） |
| `PUT /api/v1/user/` | 部分更新用户；省略字段保留，`email`/`avatar` 支持显式 `null` 清空 |
| `GET /api/v1/user/current` | 当前已认证用户 |
| `DELETE /api/v1/user/id/{user_id}` | 删除用户；保留最后一个激活超级管理员 |
| `GET /api/v1/system/global` | 读取 6 项全局配置（缓存 + 默认值）并附加前后端版本 |
| `GET /api/v1/system/setting/{key}` | 读取单个系统配置（缓存） |
| `POST /api/v1/system/setting/{key}` | 校验并写入系统配置，失效缓存并广播脱敏后的 `ConfigChanged` |

健康检查挂载在根路径，不随自定义 `OMNIPILOT_API_PREFIX` 移动。Phase 1 同时包含：
SQLite WAL + 标准 SQLx 迁移（`_sqlx_migrations`）、Argon2id 密码哈希（4 MiB/t=3/p=1，
并发信号量 2，登录失败指数退避限流）、持久密钥原子落盘与权限收紧、统一
`ApiResponse`/`ValidationIssue` 响应、系统配置缓存与敏感值事件脱敏。

## 刻意延后项

- **OTP / Passkey**：Phase 1 不实现 TOTP 绑定、校验或 Passkey 登录；创建/更新显式
  `is_otp=true` 返回 422，既有 `is_otp=true` 账号登录保持 fail-closed（401 +
  `X-MFA-Required`）。
- **其余 v3 领域端点**：站点、订阅、媒体、搜索、下载器、插件、Agent、音乐等
  `/api/v1` 域端点不在 Phase 1 范围内，后续按里程碑实现。
- **其余认证渠道**：Agent 授权字段 `agent_authorization_id` 在 Phase 1 一律拒绝；
  不实现上游完整的 OAuth/Passkey/渠道登录。

## RESTful 状态码约定

| 状态码 | 使用场景 |
| --- | --- |
| `200` | 成功；统一响应 `{success:true,message:"",data:...}`（登录为裸 `TokenResponse`） |
| `400` | 业务性错误（如初始化两次密码不一致、删除当前登录用户） |
| `401` | 未认证/凭据错误/令牌过期；带 `WWW-Authenticate: Bearer`；OTP 挑战另带 `X-MFA-Required: true` |
| `403` | 已认证但权限不足或全局配置 token 不匹配 |
| `404` | 资源不存在 |
| `409` | 冲突（重复初始化、用户名重复、移除最后一个激活超级管理员） |
| `422` | 参数或业务校验失败：顶层 `message="请求参数不正确"`，`data` 为非空 `ValidationIssue[]`，每项含 `location`/`message`/`error_type` |
| `429` | 登录限流锁定；带 `Retry-After` 秒数（5 次失败后锁 30s，此后翻倍，封顶 900s） |
| `500` | 未预期内部错误（不泄漏细节） |
| `503` | 就绪检查失败（`{"status":"not_ready"}`） |

## 实测数据

环境：macOS arm64，release 构建，单进程，临时数据目录；本次交付测量。

| 指标 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo test --workspace` | 111 个测试全部通过 |
| release 二进制大小 | 3,771,888 bytes |
| 空闲常驻 RSS | 9,552 KB（约 9.33 MB） |
| 初始化 + 登录 + 单流业务请求后 RSS | 10,800 KB（约 10.55 MB） |
| 16 路并发登录峰值 RSS | 11,984 KB（约 11.70 MB） |
| 16 路并发登录 | 16/16 返回 200，Argon2 并发受信号量 2 约束 |
| `SIGTERM` 优雅退出码 | 0 |

> RSS 为 `ps -o rss=` 采样值，受平台/分配器/测量时点影响；单流 RSS 低于 15 MB
> 发布预算。并发登录峰值仅记录本次 16 路压测观测，不构成其他并发度的保证。
