> **Frozen reference（已归档）**：本文档是 Route A 重构前对旧上游 v3 契约的静态提取，仅作历史对照；OmniPilot 当前不实现本文档描述的旧响应壳与旧路由，当前实现见 [PR #5 Route A](../milestones/pr5-route-a.md) 与 [README](../../README.md)。

# MoviePilot v3 契约基线

> **用途**：OmniPilot Phase 0 的上游契约单一事实来源，供后续 Phase 对齐 API、数据模型、事件与媒体识别行为。
> **上游基线**：`jxxghp/MoviePilot` `v3` 分支，HEAD `eba3840`（`feat(local-library): 支持分库封面上传和按成员权限读取`）；本地只读快照 `历史只读快照（未随仓库分发）`，提取期间未修改。
> **提取方式**：逐文件阅读上游源码（`app/api/`、`app/db/models/`、`app/schemas/types.py` 等）并用 Python AST/静态扫描核对计数；不凭记忆猜测，不拷贝上游实现代码。文中的 `路径.py:行号` 均指该快照。

## 目录

- [0. 总览](#0-总览)
- [1. API 路由总览](#1-api-路由总览)
  - [1.1 P0 核心域](#11-p0-核心域)（认证与系统配置、媒体识别、TMDB/豆瓣、站点、搜索、下载）
  - [1.2 P1 域](#12-p1-域)（订阅、整理/历史、存储、媒体服务器）
  - [1.3 v3 新增域](#13-v3-新增域)（音乐库、AI Agent 与 MCP、插件管理与表单 Schema、工作流、规则、推荐、通知等）
  - [1.4 其余功能域](#14-其余功能域)（Bangumi、AniList、探索）
  - [1.5 其余域端点计数与自查](#15-其余域端点计数与自查)
- [2. 核心数据表 Schema 摘要](#2-核心数据表-schema-摘要)
- [3. 核心事件总线清单](#3-核心事件总线清单)
- [4. 黄金识别样本与复现](#4-黄金识别样本与复现)

## 0. 总览

| 维度 | 数量 | 口径与出处 |
|---|---:|---|
| HTTP 端点 | **550** | 去重后的 `(method, full path)` 对；51 个有路由的端点模块（另有 `transferhistory.py` 为无路由辅助模块）。按 549 个路由装饰器展开：`mediaserver.py:1525-1536` 的 `api_route("/stream", methods=["GET","HEAD"])` 计 2 条 |
| 路由挂载规格 | 48 | `app/api/routers.py::API_V1_ROUTER_SPECS`（同一模块可挂多个前缀：`github`、`mcpkey`） |
| 方法分布 | GET 319 / POST 157 / DELETE 44 / PUT 27 / PATCH 2 / HEAD 1 | 同上，AST 扫描 |
| P0 / P1 / v3+其余 | 208 / 120 / 222 | 本文档 §1.1 / §1.2 / §1.3+§1.4，互不重叠 |
| ORM 数据表 | **46** | `app/db/models/*.py` 中继承 `Base` 的全部模型类；表名默认取类名小写，4 张渠道表显式 `__tablename__` |
| 异步广播事件 `EventType` | **35** | `app/schemas/types.py::EventType`（`260-334`） |
| 同步链式事件 `ChainEventType` | **26** | `app/schemas/types.py::ChainEventType`（`378-434`） |
| 媒体识别黄金样本 | **407** | `crates/omni-meta/tests/fixtures/metainfo_golden_cases.json`；其中路径样本 71、标题样本 336 |

### 0.1 API 根路径与装配

- 默认根路径 `/api/v1`，来自运行期配置 `API_V1_STR`（`app/runtime/config.py:323`），可配置。
- 端点模块导出 `ResponseAPIRouter`（`app/api/endpoints/*.py`）；`app/api/routers.py::API_V1_ROUTER_SPECS` 声明「router → 相对前缀 → tags」；`app/api/apiv1.py:9-15` 聚合出 `api_router`；生产装配在 `app/startup/initializers/routers.py:70-93` 的 `init_routers(app, api_prefix)`，按 `f"{api_prefix}{spec.prefix}"` 挂载，由启动生命周期调用（`app/startup/lifecycle/__init__.py:523`）。
- 未登记在 `API_V1_ROUTER_SPECS` 的模块通过宿主 router 的 `routes.extend` 挂载（真实完整路径已计入本文档）：`settings` / `module` / `identifier` → `/api/v1/system`（`app/api/endpoints/system.py:105-106,1320`）；`submaintenance` → `/api/v1/subscribe`（`subscribe.py:121`）；`pluginfolder` → `/api/v1/plugin`（`plugin.py:101`）。
- 统一 JSON 响应壳为 `Response[T] = {success: bool, message: str, data: T | null}`（`app/schemas/response.py:15-47`）；原始模型/列表/文件/SSE/HTML 响应在各端点行单独标注。详细鉴权机制（JWT Bearer、API Key/Token、资源 Cookie、操作权限、Passkey/OTP、MCP key 等）见 §1.1.1。
- 不在 v1 清单内的路由：`/api/v3`（Radarr/Sonarr 兼容，`app/api/servarr.py`）、`/cookiecloud`（`app/api/servcookie.py`）、根路径健康检查；OpenAPI 文档位于 `{API_V1_STR}/openapi.json`，`/docs`、`/redoc` 受 `API_DOCS_ENABLE` 开关控制（`app/factory.py:374,399-403`）。

### 0.2 口径与限制

- 端点为**静态契约**：方法、完整路径、鉴权依赖、摘要与核心请求/响应字段均来自路由装饰器、函数签名、`response_model` 与 Pydantic 模型；运行期行为（中间件、数据库/外部服务可用性、配置开关）未在 Phase 0 实测。
- 「核心字段」对 P0 / P1 / v3 重点域逐端点展开；其余域（§1.4）列全方法、路径、鉴权、摘要与关键字段。字段列表不替代 OpenAPI 全量 schema，嵌套模型的完整定义以文中引用的上游 schema 文件为准。
- 数据表 Schema 为 ORM 模型摘要（表名、主键、索引/唯一约束、字段用途）；不含历史迁移脚本与运行期数据。
- 本文档基于快照 `eba3840`；上游后续变更需重新提取并更新本文档。

## 1. API 路由总览

### 1.1 P0 核心域

本节覆盖 OmniPilot Phase 0 需要对齐的 MoviePilot v3 核心域 REST 契约（上游快照 `eba3840`）。所有端点均来自对 `app/api/endpoints/*.py` 装饰器、函数签名与 `response_model` 的静态提取；未在 `app/api/routers.py` 直接登记的 `settings.py`、`module.py`、`identifier.py` 经 `system.py` 内嵌挂载，已在 1.1.1 说明。

#### 1.1.1 API 前缀与鉴权机制

**前缀与挂载链路**

- 默认前缀 `/api/v1`：`app/runtime/config.py:323` 定义 `API_V1_STR: str = Field(default="/api/v1")`。
- 路由清单：`app/api/routers.py:74-121` 的 `API_V1_ROUTER_SPECS`，每项 `RouterSpec(router, prefix, tags)`；本部分相关前缀：`/auth`、`/login`、`/user`、`/mfa`、`/authorization`、`/site`、`/media`、`/media/classification`、`/search`、`/douban`、`/tmdb`、`/system`、`/download`、`/dashboard`、`/torrent`。
- 聚合路由：`app/api/apiv1.py:9-15` 以 `include_router(spec.router, prefix=spec.prefix)` 生成 `api_router`（相对前缀聚合入口）；生产装配在 `app/startup/initializers/routers.py:70-93` 的 `init_routers(app, api_prefix)`，对每个 spec 以 `prefix=f"{api_prefix}{spec.prefix}"` 直接 `include_router` 到应用（不经过 `api_router`），由 `app/startup/lifecycle/__init__.py:523` 启动生命周期调用。
- `app/factory.py` 的 `create_app()` 负责装配中间件、异常处理、文档与动态插件路由（OpenAPI 位于 `{API_V1_STR}/openapi.json`，见 `factory.py:374`；插件动态路由前缀 `{API_V1_STR}/plugin`，见 `factory.py:446`），模块级 `app = create_app()`（`factory.py:455`）；v1 路由在启动时挂载。
- 内嵌路由：`app/api/endpoints/system.py:105` 执行 `router.routes.extend(system_identifiers_router.routes)`（identifier.py），`:106` extend `module.router.routes`，`:1320` extend `system_settings_router.routes`（settings.py）。三者**只**挂载在 `/api/v1/system` 前缀下，`settings.py`、`module.py`、`identifier.py` 均不在 `routers.py` 的 import/登记清单中。
- 边界：`init_routers` 另行挂载 `/api/v3`（`app/api/servarr.py`，Radarr/Sonarr 兼容）与 `/cookiecloud`（`app/api/servcookie.py`），两者不属于 `/api/v1` 清单，不计入本节端点数；健康检查路由由 `install_health_routes` 挂载在根路径 `/health/live`、`/health/ready`（`factory.py:19,398`；`app/adapters/web/health.py:39-59`），同样不计入。

**鉴权机制与依赖**

| 机制 | 提取位置 / 校验依赖 | 说明与适用范围 |
|---|---|---|
| JWT Bearer（访问令牌） | `OAuth2PasswordBearer(auto_error=False, tokenUrl=f"{API_V1_STR}/login/access-token")`（`app/adapters/web/security/access.py:34-37`）→ `verify_token`（`access.py:308-353`） | `POST /api/v1/login/access-token` 签发（HS256，`purpose="authentication"`）；载荷字段见 `app/schemas/token.py` 的 `TokenPayload`（`sub/username/super_user/level/exp/purpose`，渠道令牌另含 `agent_authorization_id/agent_channel/agent_channel_user/agent_operation/agent_method/agent_path`）。有效期 `ACCESS_TOKEN_EXPIRE_MINUTES` 默认 `60*24*8` 分钟（8 天，`config.py:341`）；**无独立 refresh 端点**，过期后需重新登录或经插件票据兑换。`verify_token` 成功后自动写/续资源 Cookie。 |
| API Key / API Token（固定凭据） | `_get_api_key`（`X-API-KEY` 头或 `apikey` 查询参数，`access.py:141-149`）；`_get_api_token`（`X-API-KEY` 头或 `token` 查询参数，`access.py:131-139`）；均与 `API_TOKEN` 设置比对（`API_TOKEN` 默认 `None`，可被 `SettingPolicy` 规范化/随机补全，见 `config.py:346-349`） | `verify_token` 优先级为 **JWT > API Key > API Token**；高优先级凭据存在但无效时直接 401，不回退（`access.py:340-351`）。固定凭据通过后返回当前超级用户身份（`validate_api_credential_identity`，账号失权 401、身份服务未初始化 503）。`verify_apitoken`（`access.py:409-421`，`X-API-KEY`/`?token=`）用于 `*2` 兼容端点，以及消息、订阅列表、立即整理、Webhook 等固定凭据兼容入口（见各域端点表）；`verify_apikey`（`access.py:424-436`，`X-API-KEY`/`?apikey=`）用于插件侧与 Servarr/MCP 等集成入口（见 `app/api/servarr.py`、`app/api/dependencies/mcpkey.py`）。 |
| 资源 Cookie（短时资源令牌） | `APIKeyCookie(name=PROJECT_NAME)`（`access.py:38-42`）→ `verify_resource_token`（`access.py:355-369`） | Cookie 名默认 `MoviePilot`（`PROJECT_NAME`，`config.py:321`）；令牌 `purpose="resource"`，用 `RESOURCE_SECRET_KEY` 签名，有效期 `RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS` 默认 1800 秒（`config.py:342`）。由登录/Passkey 完成/插件票据兑换写入，`verify_token` 在 JWT 成功时按剩余有效期 `< TTL/3` 或身份声明不匹配时刷新（`set_or_refresh_resource_token_cookie`，`access.py:208-290`；HttpOnly、SameSite=Lax、HTTPS 时 Secure）。**仅** `verify_resource_token` 系依赖（SSE/图片/日志/进度/消息、`require_operation_token(..., resource=True)`）接受 Cookie；普通 JSON API 的 `verify_token` **不接受**仅 Cookie 认证。媒体流另有 `verify_media_stream_token`（`access.py:371-394`，Bearer 优先，非本部分端点）。 |
| 登录用户/管理员/操作权限 | `get_current_active_user` / `get_current_active_user_async`（`app/api/dependencies/auth.py:138-166`）；`get_current_active_superuser` / `_async`（`auth.py:458-477`）；`require_web_operation` / `_async(operation_id)`（`auth.py:280-303`） | 用户依赖最终调用 `verify_token` 并校验账号激活；管理员依赖再校验 `is_superuser`（403 "用户权限不足"）。`require_web_operation*` 以服务端固定操作名查 `authorize_web_operation`（`app/domain/authorization.py:517+`，规则表 `WEB_OPERATION_REQUIREMENTS`；超管放行；渠道主体按 `CHANNEL_OPERATION_SCOPES` 能力范围）；未登记操作仅超管可执行。 |
| 操作令牌 / 渠道令牌 | `require_operation_token(*operation_ids, resource=False)`（`auth.py:306-342`） | 用于 media/search/tmdb 的受控读取操作。普通用户按实时权限复核任一 operation；渠道令牌（`agent_authorization_id` 非空）在 `verify_token` 先校验 `agent_method`+`agent_path` 与当前请求一致（不符 403），再由本依赖校验 `agent_operation` 命中允许集合。`resource=True` 时改用 `verify_resource_token`，仅接受资源 Cookie（供 SSE 流）。 |
| 操作令牌 / 二次验证（OTP） | `UserChain().user_authenticate(username, password, mfa_code=otp_password)`（`login.py:191`）；MFA 端点 `get_current_active_user`/`_async` | 登录表单可带 `otp_password`（TOTP）。密码通过但需二次验证时返回 HTTP 401，头 `X-MFA-Required: true`，体为 `Response[MfaChallenge]`（`success=false,message="需要二次验证",data={mfa_methods:[...]}`，`login.py:193-212`）。连续失败按 IP+用户名指数退避，429 带 `Retry-After`（`login.py:178-189`）。OTP 绑定/关闭端点位于 `/api/v1/mfa/otp/*`。 |
| Passkey（WebAuthn） | `verify_token` 系依赖 + `PasskeyService`；认证端点公开 | 浏览器通行密钥（`/mfa/passkey/register|authenticate/*`）与原生固定 RP 通行密钥（`/mfa/passkey/native/*`，平台 `ios|android|harmony`，`app/application/security/passkey.py:24`）两套流程，均以一次性 `transaction_token` 绑定 challenge。认证成功返回原始 `Token` 并写资源 Cookie；原生实例入口声明 `POST /mfa/passkey/native/instance` 仅超管。 |
| MCP key | `verify_mcp_access`（`app/api/dependencies/mcpkey.py`） | 仅用于 `/api/v1/mcp`、`/api/v1/mcp/keys` 等 MCP 端点（`routers.py:117-119`），与普通 API 的 Bearer/API_TOKEN 分离；个人 MCP key 与全局 `API_TOKEN` 两种凭据及来源校验。MCP 域不在本部分覆盖范围，详见 §1.3.2.2。 |
| 其他公开凭据 | 见各端点 | 初始化接口在未初始化时公开；`GET /api/v1/system/global?token=moviepilot` 以固定字面量校验（`system.py:512`，不符 403）；`/system/notification-image`、`/system/img/{proxy}/{token}` 以签名/限时凭证代替用户鉴权（`system.py:447,490`）；`/auth/exchange` 以一次性票据兑换令牌。 |

**统一响应包装与错误约定**

- 实际包装为 `Response[T]`（`app/schemas/response.py:15-47`）：`{success: bool, message: str（默认 ""）, data: T | null}`；**不是** `code/message/data`。`message` 会经 `public_error_message` 去内部术语并按当前请求语言本地化。
- `ResponseAPIRoute`（`app/api/response.py:156+`）会把未声明为 `Response[...]` 的 JSON 路由自动包装成 `Response[T]`（`T` 取原 `response_model`，如 `List[Site]`、`ClassificationPolicy`）；显式 `response_model=Response[T]` 的不再重复包装。带 `RAW_RESPONSE_OPENAPI_KEY` 或 `response_model=None` + 原生 `Response`/`StreamingResponse` 的端点返回原始体，见各表“关键响应字段”列标注。
- 错误响应：`HTTPException` 统一转为 `{success:false, message:<本地化 detail>}` 并保留状态码与响应头（`app/factory.py:216-260`）；请求校验失败 422 为 `{success:false, message:"请求参数不正确", data:[ValidationIssue{location:list[str|int], message:str, error_type:str}]}`（`app/factory.py:279-310`，`app/schemas/response.py:50-57`）；OpenAPI 默认声明 400/401/403/404/409/422/500（`app/api/response.py:22-31`）。401 通常带 `WWW-Authenticate: Bearer`；登录 MFA 挑战为 401+`X-MFA-Required`；登录限流 429+`Retry-After`。
- 集合分页约定：`CompatiblePageParam`（`page>=1`）与 `CompatibleCountParam`（`count` 1..200）同时省略时保留全量返回；提供任一即启用分页，默认每页 50（`COLLECTION_DEFAULT_PAGE_SIZE`）；响应头 `X-Total-Count`、`X-Result-Count`、`X-Page`、`X-Page-Size`（`app/api/response.py:101-140`）。下表“关键请求字段”中的 `page,count` 均指该兼容分页参数。
- 本部分原始响应端点（不套 `Response[T]`）：`/login/access-token`、`/auth/exchange`、`/mfa/passkey/authenticate/finish`、`/mfa/passkey/native/authenticate/finish` 返回原始 `Token`；`/system/img/{proxy}`、`/system/cache/image`、`/system/notification-image`、`/system/img/{proxy}/{token}` 返回图片字节（可 304）；`/system/progress/{process_type}`、`/system/message`、`/system/logging` 与 `/search/*/stream` 返回 SSE 流；`/system/logging/download/{name}` 返回日志文件流。

#### 1.1.2 auth（插件认证入口）

职责：发现可用认证方式，并把插件认证成功后签发的一次性票据兑换为宿主登录令牌（`app/api/endpoints/auth.py:1-117`）。挂载前缀 `/api/v1/auth`。端点数：**2**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/auth/providers` | 公开 | 认证方式发现（插件认证方式与系统内置匿名方式） | `page`, `count`（兼容分页） | `data: list[AuthProviderInfo{id,type,name,enabled,method,icon,component,plugin_id,remote{id,url,name}}]` |
| POST | `/api/v1/auth/exchange` | 公开（一次性票据） | 插件认证票据兑换宿主登录令牌 | body: `{ticket: str}`（`AuthExchangeRequest`，`auth.py:28-33`） | 原始 `Token{access_token,token_type,super_user,user_id,user_name,avatar,level,permissions}`（`RAW_RESPONSE_OPENAPI_KEY`，`auth.py:75`）；同时写资源 Cookie |

关键行为：`/providers` 返回系统内置方式（含 passkey 可用性等，`auth.py:36-58`）与插件注册的认证提供方；`/exchange` 调用 `service.build_token_response(user)` 并 `set_or_refresh_resource_token_cookie`（`auth.py:105-116`）。

#### 1.1.3 login（登录与实例初始化）

职责：首次实例初始化、账号密码登录签发 JWT、登录页壁纸/海报（`app/api/endpoints/login.py:1-268`）。挂载前缀 `/api/v1/login`。端点数：**5**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/login/initialization` | 公开 | 实例初始化状态 | — | `data: InitializationStatus{initialized: bool, configured_username: str\|null}` |
| POST | `/api/v1/login/initialization` | 公开（仅未初始化时） | 初始化超级管理员与 API Key | body `InitializationRequest{username: str(1-50), password: str(6-50), confirm_password: str, api_key: str(16-256)}` | `data: null`；已初始化 409，参数/一致性错误 400/422 |
| POST | `/api/v1/login/access-token` | 公开（表单凭据） | 登录签发访问令牌 | form `OAuth2PasswordRequestForm{username,password,grant_type?,scope?,client_id?,client_secret?}` + `otp_password: str?` | 原始 `Token`（不包装）；需二次验证时 401 + `X-MFA-Required: true` + `Response[MfaChallenge]{data:{mfa_methods:list[str]}}`；限流 429+`Retry-After`；同时写资源 Cookie |
| GET | `/api/v1/login/wallpaper` | 公开 | 登录页壁纸 | — | `data: str`（壁纸 URL；无壁纸时 `success=false`） |
| GET | `/api/v1/login/wallpapers` | 公开 | 登录页电影海报列表 | `page`, `count` | `data: list[str]` |

关键行为：`access-token` 使用 `form_data.username/password` 调用 `UserChain().user_authenticate(..., mfa_code=otp_password)`，签发 `Token{token_type:"bearer", ...}` 并写资源 Cookie（`login.py:167-250`）；`initialization` 的 GET 在部署配置提供 `SUPERUSER` 时返回 `configured_username`（`app/schemas/initialization.py:11-20`）。

#### 1.1.4 user（用户与个人配置）

职责：管理员维护用户账号/权限，普通用户读取和修改自身资料、头像与个人配置（`app/api/endpoints/user.py:1-299`）。挂载前缀 `/api/v1/user`。端点数：**11**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/user/` | `get_current_active_superuser_async` | 用户列表 | `page`, `count` | `data: list[User]`；响应头 `X-Total-Count` |
| POST | `/api/v1/user/` | `get_current_active_superuser_async` | 创建用户 | body `UserCreate{name,email?,password?,settings?,permissions?}` | `data: null` |
| PUT | `/api/v1/user/` | `get_current_active_superuser_async` | 更新用户 | body `UserUpdate{id,name,email?,password?,settings?,permissions?}` | `data: null` |
| PUT | `/api/v1/user/current` | `get_current_active_user_async` | 更新当前用户资料 | body `CurrentUserUpdate{email?,avatar?,settings?,password?}` | `data: User` |
| GET | `/api/v1/user/current` | `get_current_active_user_async` | 查询当前用户 | — | `data: User` |
| POST | `/api/v1/user/avatar/{user_id}` | `get_current_active_user_async`（本人或超管） | 上传用户头像 | path `user_id:int`；multipart `file: UploadFile` | `data: FileNameData{filename: str\|null}` |
| GET | `/api/v1/user/config/{key}` | `get_current_active_user_async` | 查询个人配置 | path `key:str` | `data: ValueData{value: JsonData}` |
| POST | `/api/v1/user/config/{key}` | `get_current_active_user_async` | 设置个人配置 | path `key:str`；body `value: JsonData`（可空） | `data: null` |
| DELETE | `/api/v1/user/id/{user_id}` | `get_current_active_superuser_async` | 按 ID 删除用户 | path `user_id:int` | `data: null` |
| DELETE | `/api/v1/user/name/{user_name}` | `get_current_active_superuser_async` | 按用户名删除用户 | path `user_name:str` | `data: null` |
| GET | `/api/v1/user/{username}` | `get_current_active_user_async` | 查询用户详情（本人或超管） | path `username:str` | `data: User`；他人查询且非超管 403，不存在 404 |

关键行为：`User` 字段见 `app/schemas/user.py`（`id,name,email,avatar,settings,permissions` 等）；`GET /{username}` 明确“本人或超管”校验（`user.py:289-299`）；`UserCreate/UserUpdate/CurrentUserUpdate` 见 `app/schemas/user.py:56-92`。

#### 1.1.5 mfa（OTP 与 Passkey 多因素认证）

职责：当前用户绑定/关闭 TOTP OTP、注册/列出/删除 Passkey；公开的 Passkey（浏览器与原生固定 RP）登录流程（`app/api/endpoints/mfa.py:1-941`）。挂载前缀 `/api/v1/mfa`。端点数：**15**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/mfa/otp/generate` | `get_current_active_user` | 生成 OTP 验证 URI | — | `data: OtpGenerateData{secret, uri}` |
| POST | `/api/v1/mfa/otp/verify` | `get_current_active_user_async` | 绑定并验证 OTP | body `OtpVerifyRequest{uri:str, otpPassword:str}` | `data: null` |
| POST | `/api/v1/mfa/otp/disable` | `get_current_active_user_async` | 关闭当前用户的 OTP | body `OtpDisableRequest{password:str}` | `data: null` |
| POST | `/api/v1/mfa/passkey/register/start` | `get_current_active_user` | 开始注册 PassKey | — | `data: PasskeyStartData{options: dict, transaction_token: str}` |
| POST | `/api/v1/mfa/passkey/register/finish` | `get_current_active_user` | 完成注册 PassKey | body `PassKeyRegistrationFinish{credential:dict, transaction_token:str, name:str="通行密钥"}` | `data: null` |
| POST | `/api/v1/mfa/passkey/authenticate/start` | 公开 | 开始 PassKey 认证 | body `PassKeyAuthenticationStart{username?: str}`（空=可发现凭据无用户名认证） | `data: PasskeyStartData{options, transaction_token}` |
| POST | `/api/v1/mfa/passkey/authenticate/finish` | 公开 | 完成 PassKey 认证 | body `PassKeyAuthenticationFinish{credential:dict, transaction_token:str}` | 原始 `Token`（`mfa.py:473` 标记 raw）；写资源 Cookie |
| GET | `/api/v1/mfa/passkey/native/status` | 公开 | 原生通行密钥状态 | query `platform: ios\|android\|harmony`, `instance_url?:str` | `data: NativePasskeyStatusData{available:bool, enabled:bool, reason?:str}` |
| POST | `/api/v1/mfa/passkey/native/instance` | `get_current_active_superuser` | 声明当前 App 原生通行密钥实例入口 | body `NativePasskeyInstanceSetup{platform: ios\|android\|harmony, instance_url:str}` | `data: NativePasskeyStatusData` |
| POST | `/api/v1/mfa/passkey/native/register/start` | `get_current_active_user` | 开始原生通行密钥注册 | body `NativePasskeyRegistrationStart{name?:str, platform, instance_url:str}` | `data: PasskeyStartData{options, transaction_token}` |
| POST | `/api/v1/mfa/passkey/native/register/finish` | `get_current_active_user` | 完成原生通行密钥注册 | body `NativePasskeyRegistrationFinish{credential:dict, transaction_token:str}` | `data: null` |
| POST | `/api/v1/mfa/passkey/native/authenticate/start` | 公开 | 开始原生通行密钥认证 | body `NativePasskeyAuthenticationStart{username?:str, platform, instance_url:str}` | `data: PasskeyStartData{options, transaction_token}` |
| POST | `/api/v1/mfa/passkey/native/authenticate/finish` | 公开 | 完成原生通行密钥认证 | body `NativePasskeyAuthenticationFinish{credential:dict, transaction_token:str}` | 原始 `Token`（`mfa.py:775` 标记 raw）；写资源 Cookie |
| GET | `/api/v1/mfa/passkey/list` | `get_current_active_user` | 当前用户 PassKey 列表 | `page`, `count` | `data: list[PasskeyInfo{id,name,created_at,last_used_at,aaguid,transports,client,platform}]`；`X-Total-Count` |
| POST | `/api/v1/mfa/passkey/delete` | `get_current_active_user_async` | 删除当前用户 PassKey | body `PassKeyDeleteRequest{passkey_id:int, password:str}` | `data: null`（密码错误/不存在时 `success=false`+message） |

关键行为：请求模型定义于 `mfa.py:129-285`，响应模型见 `app/schemas/mfa.py`；`native/status` 的 `reason` 取值 `platform_not_configured`/`instance_url_not_configured`/`instance_url_mismatch`（`schemas/mfa.py:42-49`）；`native/instance` 通过 `get_current_active_superuser` 校验并返回最新状态（`mfa.py:570-595`）。OTP `generate` 返回 `secret` 与 `otpauth` URI，`verify` 校验后写入用户设置。

#### 1.1.6 authorization（渠道授权管理）

职责：超管管理通知渠道成员的审批/角色/能力范围，普通登录用户生成渠道账号关联码（`app/api/endpoints/authorization.py:1-233`）。挂载前缀 `/api/v1/authorization`。端点数：**6**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/authorization/binding` | `get_current_active_user` + `oauth2_scheme_manual_error`（强制本地网页账号的 Bearer JWT，`authorization.py:56-79`） | 生成当前账号的渠道关联码（5 分钟一次性码） | 无 body；Bearer 头必填；渠道主体/非 local 账号 403，授权服务未就绪 503 | `data: ChannelBindingData{code:str, expires_at:float}`（高熵码只返回一次） |
| GET | `/api/v1/authorization/` | `_administrator`（本地网页超管：`get_current_active_superuser` + Bearer 头 + `account_type=="local"`，`authorization.py:82-91`） | 渠道成员与待审批列表 | — | `data: ChannelAuthorizationData{members:list[ChannelMember], channels:list[AuthorizationChannel{id,name,channel,enabled}], scopes:list[ChannelScope]}` |
| POST | `/api/v1/authorization/batch` | `_administrator`（本地网页超管） | 批量审批/拒绝/停用/删除成员 | body `ChannelMemberBatch{action: approve\|reject\|disable\|delete, members:list[{id,expected_updated_at}], scopes:list[ChannelScope], confirm_approved:bool}` | `data: ChannelMemberBatchResult{members:list[ChannelMember], deleted_ids:list[str]}` |
| DELETE | `/api/v1/authorization/{member_id}` | `_administrator`（本地网页超管） | 删除渠道成员 | path `member_id:str`；body `ChannelMemberDelete{expected_updated_at:float, confirm_approved:bool}` | `data: null` |
| PUT | `/api/v1/authorization/{member_id}` | `_administrator`（本地网页超管） | 更新成员状态/角色/能力 | path `member_id:str`；body `ChannelMemberUpdate{status: approved\|rejected\|disabled, role: member\|admin, scopes:list[ChannelScope]}` | `data: ChannelMember` |
| POST | `/api/v1/authorization/` | `_administrator`（本地网页超管） | 手工新增渠道成员 | body `ChannelMemberCreate{notification_id:str, sender_id:str, display_name:str, status, role, scopes}` | `data: ChannelMember`；冲突 409，参数 400 |

关键行为：`_administrator` 仅接受“本地网页登录系统管理员”（Bearer 必须存在，渠道管理员/非 local 账号 403，`authorization.py:82-91`），渠道管理员不能修改公共授权。`ChannelScope = Literal["search","subscribe","download","schedule","agent_chat","library"]`；`ChannelMember` 字段见 `app/schemas/authorization.py:11-31`（`id,notification_id,channel,source,sender_id,display_name,status,role,scopes,linked_username,origin,...`）。写操作返回 `message="授权已保存。若原渠道仍可用，后台会私发回执。"`（`authorization.py:49`）。

#### 1.1.7 settings（系统设置合同与受控更新，内嵌于 /system）

职责：系统设置的合同发现、读取、校验与受控更新（`app/api/endpoints/settings.py:1-266`）；路由未在 `routers.py` 登记，由 `system.py:1320` extend 到 `/api/v1/system`。端点数：**6**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/system/setting/{key}` | `get_current_active_superuser_async` | 查询单个系统设置值 | path `key:str` | `data: ValueData{value: JsonData}` |
| POST | `/api/v1/system/setting/{key}` | `get_current_active_superuser_async` | 更新单个系统设置（兼容入口） | path `key`；body `value: list\|dict\|bool\|int\|str\|null`；query `expected_revision?:str` | `data: JsonObject`（服务返回的更新结果，含 `message`/修订/前后值等） |
| GET | `/api/v1/system/settings/catalog` | `get_current_active_superuser_async` | 分页列出轻量设置合同（不读当前值） | query `group="all"`, `keyword?`, `source?("settings"\|"systemconfig")`, `offset=0(≥0)`, `limit=100(1..500)` | `data: JsonObject{matched_count, ...设置合同定义}` |
| GET | `/api/v1/system/settings/describe/{setting_key}` | `get_current_active_superuser_async` | 读取单个设置的完整合同（可含当前值） | path `setting_key:str`；query `include_value=True`, `show_secrets=False` | `data: JsonObject`（设置合同；`include_value` 时附当前值） |
| GET | `/api/v1/system/settings` | `get_current_active_superuser_async` | 按设置键/分组/关键词查询设置及值 | query `setting_key?`, `group="all"`, `keyword?`, `include_values?:bool`（精确键默认 True，列表默认 False）, `show_secrets=False` | `data: JsonObject`（单个值或匹配列表，含 `revision` 等） |
| POST | `/api/v1/system/settings` | `get_current_active_superuser_async` | 按操作语义受控更新设置 | body `SystemSettingsUpdateRequest{setting_key:str, value:Any, operation: replace\|merge_dict\|upsert_list_item\|remove_list_item="replace", remove_keys:list[str], match_field?:str, match_value?:Any, expected_revision?:str}` | `data: JsonObject{message, previous_revision?, revision, previous_value?, saved_value?, values_redacted?}`；版本冲突 409，`ValueError` 返回 `success=false` |

关键行为：`expected_revision` 用于乐观并发；`show_secrets` 读取未脱敏值“仅可在明确授权后使用”（`settings.py:160-180`）；`SystemSettingsService.catalog/describe/query/update` 返回结构见 `app/application/settings/service.py:413-560,703-850`。`SystemSettingsUpdateRequest` 字段见 `app/schemas/system.py:155-214`。

#### 1.1.8 system（系统运维与兼容接口）

职责：系统设置（公开/全局）、图片代理、数据库备份、环境变量、日志/进度/消息流、版本与更新、调度触发、过滤规则与网络测试、通知模板预览（`app/api/endpoints/system.py:1-1419`）。挂载前缀 `/api/v1/system`。本模块自身端点 **37** 个（另有 settings 6、module 4、identifier 2 内嵌于同一前缀，分列于 1.1.7/1.1.9/1.1.10）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/system/img/{proxy}` | `verify_resource_token`（Cookie） | 图片代理 | path `proxy:bool`；query `imgurl:str, proxy=false, cache=false, use_cookies=false, maxWidth?:int(1..2048), quality?:int(0..100)`；header `If-None-Match` | 原始图片字节（jpeg/png/webp）或 304 |
| GET | `/api/v1/system/cache/image` | `verify_resource_token`（Cookie） | 缓存图片代理 | query `url:str`；header `If-None-Match` | 原始图片字节或 304 |
| GET | `/api/v1/system/notification-image` | 公开（企业微信图片签名 URL） | 通知图片代理 | query `url:str`；header `If-None-Match` | 原始图片字节；签名无效 404，取图失败 502 |
| GET | `/api/v1/system/img/{proxy}/{token}` | 公开（群晖 Chat 限时凭证） | 通知图片中转 | path `proxy:bool, token:str`；header `If-None-Match` | 原始图片字节；凭证无效 404 |
| GET | `/api/v1/system/global` | 公开（query `token` 必须为 `"moviepilot"`） | 非敏感全局系统设置（登录前 UI 初始化） | query `token:str` | `data: JsonObject`（白名单配置 + `FRONTEND_VERSION/BACKEND_VERSION`，DEV 时 `BACKEND_DEV`） |
| GET | `/api/v1/system/global/user` | `get_current_active_user_async` | 用户相关系统设置 | — | `data: JsonObject` |
| GET | `/api/v1/system/database/backups` | `get_current_active_superuser_async` | 查询受管数据库备份 | `page`, `count` | `data: list[DatabaseBackupArtifactData{name,db_type,created_at,size}]` |
| POST | `/api/v1/system/database/backups` | `get_current_active_superuser_async` | 创建数据库备份 | — | `data: DatabaseBackupArtifactData` |
| POST | `/api/v1/system/database/backups/{name}/verify` | `get_current_active_superuser_async` | 校验数据库备份 | path `name:str` | `data: DatabaseBackupVerificationData{valid:bool, method:str, ...}` |
| DELETE | `/api/v1/system/database/backups/{name}` | `get_current_active_superuser_async` | 删除数据库备份 | path `name:str` | `data: null` |
| GET | `/api/v1/system/env` | `get_current_active_superuser_async` | 读取环境变量 | — | `data: JsonObject` |
| GET | `/api/v1/system/usage/statistic` | `require_web_operation_async("system.usage.statistics")` | 系统使用统计 | — | `data: JsonObject` |
| GET | `/api/v1/system/ping` | `get_current_active_user_async` | 服务存活检测 | — | `data: null` |
| POST | `/api/v1/system/env` | `get_current_active_superuser_async` | 批量更新环境变量 | body `env: dict[str, Any]` | `data: SystemEnvironmentUpdateData{success_updates: dict[str,tuple[bool\|null,str]], failed_updates: dict[str,tuple[bool\|null,str]]}` |
| GET | `/api/v1/system/progress/{process_type}` | `verify_resource_token`（Cookie） | 实时进度 SSE | path `process_type:str` | SSE `data: <JSON>` 事件流（原始 StreamingResponse） |
| GET | `/api/v1/system/setting/public/{key}` | `get_current_active_user_async` | 查询公开系统设置 | path `key:str` | `data: ValueData{value: JsonData}` |
| POST | `/api/v1/system/setting/PLUGIN_MARKET/sync-wiki` | `get_current_active_superuser_async` | 同步插件市场维基仓库 | body `PluginMarketSyncRequest{wiki_url?:str}`（可空） | `data: PluginMarketSyncData{value, repos, wiki_repos, added_count, total_count, source_url}` |
| GET | `/api/v1/system/message` | `verify_resource_token`（Cookie） | 系统消息 SSE | query `role="system"` | SSE 事件流（原始） |
| GET | `/api/v1/system/logging` | `_verify_log_resource_superuser`（资源 Cookie 且 super_user） | 查看/流式读取日志 | query `length=50`（`-1` 返回全量文本）, `logfile="moviepilot.log"` | `text/plain` 或 SSE 事件流（原始）；文件不存在 404 |
| GET | `/api/v1/system/logging/download/{name}` | `_verify_log_resource_superuser` | 下载日志 zip | path `name:str` | 日志压缩文件流（原始） |
| GET | `/api/v1/system/versions` | `verify_token` | 查询 GitHub Release 版本列表 | `page`, `count` | `data: list[JsonObject]`；获取失败 `success=false` |
| GET | `/api/v1/system/ruletest` | `require_web_operation("filter.test")` | 过滤规则测试 | query `title:str, rulegroup_name:str, subtitle?:str, trace=false` | `data: RuleTestData{title, subtitle?, rulegroup_name, rulegroup?, meta_info, media_info?, torrent_info, priority?, matched:bool, levels?:list[RuleTestLevel]}` |
| GET | `/api/v1/system/nettest/targets` | `verify_token` | 受控网络测试目标列表 | `page`, `count` | `data: list[NetTestTarget{id,name,address,icon}]` |
| GET | `/api/v1/system/nettest` | `verify_token` | 受控网络测试 | query `target_id?:str, url?:str, include?:str` | `data: TimeData{time: int\|float}`（耗时毫秒） |
| GET | `/api/v1/system/restart` | `get_current_active_superuser` | 重启系统 | — | `data: null` |
| POST | `/api/v1/system/upgrade` | `get_current_active_superuser` | Dev 更新并重启系统 | body `mode?:str`（可空） | `data: null` |
| GET | `/api/v1/system/update/status` | `get_current_active_superuser` | 查询更新状态 | — | `data: SystemUpdateStatus{supports_batch_update, auto_update, auto_update_resource, state, current_version, version?, frontend_version?, release_name?, release_notes?, published_at?, checked_at?, downloaded_bytes, total_bytes, progress, error?, can_update, can_install, updates:list[SystemUpdateItemStatus]}` |
| POST | `/api/v1/system/update/check` | `get_current_active_superuser` | 检查更新 | — | `data: SystemUpdateStatus` |
| POST | `/api/v1/system/update/download` | `get_current_active_superuser` | 下载更新包 | body `SystemUpdateRequest{target: application\|resources\|all, ...}?` | `data: SystemUpdateStatus` |
| POST | `/api/v1/system/update/install` | `get_current_active_superuser` | 安装更新 | body `SystemUpdateRequest{target: application\|resources\|all, ...}?` | `data: null` |
| GET | `/api/v1/system/runscheduler` | `get_current_active_superuser` | 手动运行服务/任务 | query `jobid:str` | `data: null`；空 jobid `success=false` |
| GET | `/api/v1/system/runscheduler2` | `verify_apitoken`（API_TOKEN） | 手动运行服务（API_TOKEN） | query `jobid:str` | `data: null` |
| GET | `/api/v1/system/notification/template/plugin/types` | `get_current_active_superuser_async` | 查询声明了通知类型的插件及模板覆盖 | — | `data: PluginNotificationTypes{plugins:list[PluginNotificationTypesItem], orphans:list[str]}` |
| GET | `/api/v1/system/notification/template/{template_type}/context` | `get_current_active_superuser_async` | 查询通知模板上下文描述 | path `template_type: NotificationTemplateKey`（场景名或 `pluginMessage:<插件ID>`） | `data: TemplateContextDescription{template_type, defaults, source_label, variables:list[str], configuration:dict, default_record?}` |
| GET | `/api/v1/system/notification/template/{template_type}/context/options` | `get_current_active_superuser_async` | 查询通知模板上下文可选记录 | path `template_type`；query `page=1(≥1), count=20(1..100), media_type?: 电影\|电视剧\|音乐, query?:str(≤100)` | `data: TemplateContextOptions{items:list[TemplateContextOption], page, count, total}` |
| POST | `/api/v1/system/notification/template/preview` | `get_current_active_superuser_async` | 预览通知模板草稿 | body `TemplatePreviewRequest{template_type, template:NotificationTemplate{title?,text?,rich_message?}, format: plain\|rich, channel:"telegram"="telegram", context:TemplateContextSelection}` | `data: TemplatePreviewResponse{valid, empty, errors:list[TemplateDiagnostic], message?, variables:list[str], variable_values, fallback_reason?, encoded_chunks}` |
| POST | `/api/v1/system/notification/template/test` | `get_current_active_superuser_async` | 试发通知模板 | body `TemplateTestRequest`（= PreviewRequest + `target:"all"`） | `data: TemplateTestResponse{accepted:bool, preview:TemplatePreviewResponse}`；`ValueError` 400 |

关键行为：`/global` 仅返回白名单配置（`system.py:515-545`）；`/database/backups` 为受管备份（`system.py:598-690`）；`/update/*` 驱动自更新状态机；`/ruletest` 返回识别元数据、匹配结果与逐档诊断（`app/schemas/system.py:317-346`）；`/nettest` 目标受控（`system.py:1142-1195`）。

#### 1.1.9 module（内置模块目录与测试，内嵌于 /system）

职责：列出系统内置模块、模块能力目录、模块设置开关及模块可用性测试（`app/api/endpoints/module.py:1-178`）；路由由 `system.py:106` extend 到 `/api/v1/system`。端点数：**4**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/system/modulelist` | `verify_token` | 内置模块列表（含启用状态） | — | `data: SystemModuleListData{modules:list[SystemModuleInfo{id,name,name_key,enabled}]}` |
| GET | `/api/v1/system/module-catalog` | `verify_token` | 模块能力目录（含当前活动状态） | — | `data: SystemModuleCatalogListData{modules:list[SystemModuleCatalogInfo{id,name,name_key,description_key,type,subtype,option_value?,enabled,active}]}` |
| GET | `/api/v1/system/module-settings` | `get_current_active_superuser_async` | 可配置模块开关列表 | — | `data: SystemModuleSettingListData{modules:list[SystemModuleSettingInfo{id,name,name_key,description_key,enabled}]}` |
| GET | `/api/v1/system/moduletest/{moduleid}` | `verify_token` | 模块可用性测试 | path `moduleid:str` | `data: null`；`success`/`message` 携带测试结果与错误信息 |

关键行为：响应模型见 `app/schemas/system.py:361-425`；`moduletest` 调用 `get_module_manager().test(moduleid)` 并返回 `(state, errmsg)`（`module.py:170-178`）。

#### 1.1.10 identifier（自定义识别词，内嵌于 /system）

职责：结构化读写自定义识别词配置（`app/api/endpoints/identifier.py:1-84`）；路由由 `system.py:105` extend 到 `/api/v1/system`。端点数：**2**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/system/identifiers` | `get_current_active_superuser_async` | 读取自定义识别词 | — | `data: JsonObject{identifiers:list[str], count?:int, message?, revision?, ...}` |
| POST | `/api/v1/system/identifiers` | `get_current_active_superuser_async` | 完整替换自定义识别词 | body `CustomIdentifiersUpdateRequest{identifiers:list[str], expected_identifiers?:list[str]}` | `data: JsonObject{count:int, identifiers:list[str], message?, ...}`；版本冲突 409 |

#### 1.1.11 dashboard（仪表盘统计）

职责：媒体数量统计、存储/进程/系统/下载器/调度进度/整理/CPU/内存/网络等仪表盘数据；`*2` 为 API_TOKEN 兼容入口（`app/api/endpoints/dashboard.py:1-293`）。挂载前缀 `/api/v1/dashboard`。端点数：**19**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/dashboard/statistic` | `get_current_active_superuser` | 媒体数量统计 | query `name?:str` | `data: Statistic{movie_count,tv_count,episode_count,music_count,user_count,movie_count_month,tv_count_month,episode_count_month,music_count_month}` |
| GET | `/api/v1/dashboard/statistic2` | `verify_apitoken`（API_TOKEN） | 媒体数量统计（API_TOKEN） | — | `data: Statistic` |
| GET | `/api/v1/dashboard/storage` | `get_current_active_superuser` | 本地存储空间 | — | `data: Storage{total_storage, used_storage}` |
| GET | `/api/v1/dashboard/storage2` | `verify_apitoken` | 本地存储空间（API_TOKEN） | — | `data: Storage` |
| GET | `/api/v1/dashboard/processes` | `get_current_active_superuser` | 进程信息 | `page`, `count` | `data: list[ProcessInfo{pid,name,status,cpu,memory,create_time,run_time}]` |
| GET | `/api/v1/dashboard/system` | `get_current_active_superuser` | 系统摘要信息 | — | `data: DashboardSystemInfo{hostname, operating_system, runtime, version}` |
| GET | `/api/v1/dashboard/downloader` | `get_current_active_superuser` | 下载器信息 | query `name?:str` | `data: DownloaderInfo{download_speed, upload_speed, download_size, upload_size, free_space}` |
| GET | `/api/v1/dashboard/downloader2` | `verify_apitoken` | 下载器信息（API_TOKEN） | — | `data: DownloaderInfo` |
| GET | `/api/v1/dashboard/schedule` | `get_current_active_superuser` | 调度服务列表 | `page`, `count` | `data: list[ScheduleInfo{id,name,name_i18n,provider,provider_i18n,execution_group,status,next_run,progress,progress_text,progress_enable,progress_detail?}]` |
| GET | `/api/v1/dashboard/schedule/{job_id}/progress` | `get_current_active_superuser` | 调度服务进度 | path `job_id:str` | `data: ScheduleProgress{id,name,name_i18n,provider,provider_i18n,execution_group,enable,value,text,status,success,started_at,finished_at,error,data}` |
| GET | `/api/v1/dashboard/schedule2` | `verify_apitoken` | 调度服务列表（API_TOKEN） | `page`, `count` | `data: list[ScheduleInfo]` |
| GET | `/api/v1/dashboard/schedule2/{job_id}/progress` | `verify_apitoken` | 调度服务进度（API_TOKEN） | path `job_id:str` | `data: ScheduleProgress` |
| GET | `/api/v1/dashboard/transfer` | `get_current_active_superuser` | 最近整理统计 | query `days=7`, `page`, `count` | `data: list[int]` |
| GET | `/api/v1/dashboard/cpu` | `get_current_active_superuser` | 当前 CPU 使用率 | — | `data: float` |
| GET | `/api/v1/dashboard/cpu2` | `verify_apitoken` | CPU 使用率（API_TOKEN） | — | `data: float` |
| GET | `/api/v1/dashboard/memory` | `get_current_active_superuser` | 内存信息 | — | `data: DashboardMemoryInfo{total, used, cached, available, usage}` |
| GET | `/api/v1/dashboard/memory2` | `verify_apitoken` | 内存信息（API_TOKEN） | — | `data: DashboardMemoryInfo` |
| GET | `/api/v1/dashboard/network` | `get_current_active_superuser` | 当前网络流量（上下行 bytes/s） | `page`, `count` | `data: list[int]` |
| GET | `/api/v1/dashboard/network2` | `verify_apitoken` | 网络流量（API_TOKEN） | `page`, `count` | `data: list[int]` |

关键行为：`*2` 端点仅通过固定 API_TOKEN 校验（`verify_apitoken`），不读取/创建成员播放记录（`dashboard.py:83-97`）；响应模型见 `app/schemas/dashboard.py:13-133`。

#### 1.1.12 media（媒体识别、搜索、详情与分类映射）

职责：媒体识别（标题/文件/二次验证）、统一媒体搜索、非 TMDB 来源到 TMDB 映射、媒体详情、季集/剧集组、分类配置与刮削（`app/api/endpoints/media.py:1-876`）。挂载前缀 `/api/v1/media`。端点数：**16**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/media/mapping` | `get_current_active_user_async` | 查询已有非 TMDB→TMDB 映射 | query `MediaMappingQuery{media_source: MediaSource(非 TMDB), media_id:str, type?:movie\|tv, season?:int(0..10000)}` | `data: MediaMapping\|null{media_source,media_id,type,season,tmdb_id,tmdb_type,tmdb_season}` |
| POST | `/api/v1/media/mapping/match` | `get_current_active_user_async` | 按需查找/生成 TMDB 关系 | body `MediaMappingMatchQuery`（同 MappingQuery 且 `type` 必填 movie\|tv） | `data: MediaMapping\|null` |
| POST | `/api/v1/media/status` | `get_current_active_user_async` | 批量查询本地入库/服务器/订阅状态 | body `list[MediaStatusQuery]`（1..50 项；每项 `media_source?, media_id?, title?, year?, mtype?, season?, music_type?`） | `data: list[MediaStatusResult{item_id?, server?, subscribed:bool, seasons:dict[int,"normal"\|"best_version"\|"best_version_full"]}]` |
| GET | `/api/v1/media/recognize` | `require_operation_token("media.recognize")` | 按标题识别媒体 | query `title:str, subtitle?:str, custom_words?:str, media_source?:MediaSource` | `data: Context{meta_info?, media_info?, torrent_info?, resource_source, match_source, candidate_recognized, media_info_is_target, match_status?, match_reason?, ...}` |
| GET | `/api/v1/media/recognize2` | `verify_apitoken` | 按标题识别（API_TOKEN） | query `title:str, subtitle?:str, custom_words?:str, media_source?:MediaSource` | `data: Context` |
| GET | `/api/v1/media/recognize_file` | `require_operation_token("media.recognize_file")` | 按文件路径识别媒体 | query `path:str, media_source?:MediaSource` | `data: Context` |
| GET | `/api/v1/media/recognize_file2` | `verify_apitoken` | 按文件路径识别（API_TOKEN） | query `path:str, media_source?:MediaSource` | `data: Context` |
| GET | `/api/v1/media/search` | `require_operation_token("media.search","media.person.search")` | 模糊搜索媒体/合集/人物/音乐 | query `title:str, type="media"`（media\|music\|collection\|person）, `page=1, count=8, media_source:MediaSourceQuery=(), music_type?:MusicEntityType` | `data: MediaSearchResults = list[MediaInfo\|MusicInfo\|MediaPerson\|MusicArtistInfo]` |
| GET | `/api/v1/media/source` | `require_operation_token("media.sources")` | 可用媒体数据源列表 | `page`, `count` | `data: list[MediaSourceInfo{name, media_source:MediaSource, media_types:list[MediaType], classification_fields:list[ClassificationFieldDefinition]}]` |
| POST | `/api/v1/media/scrape/{storage}` | `require_web_operation("media.scrape")` | 手动刮削文件 | path `storage="local"`；body `FileItem{path, storage, type?, name?, basename?, extension?, size?, children?, ...}`；query `media_source?, media_id?, type_name?:MediaType, music_type?, episode_group?` | `data: null` |
| GET | `/api/v1/media/category/config` | `get_current_active_user` | 读取媒体分类配置 | — | `data: CategoryConfig{movie?:dict[str,CategoryRule\|null], tv?:dict[str,CategoryRule\|null]}` |
| GET | `/api/v1/media/category` | `verify_token` | 读取媒体分类映射 | — | `data: MediaCategoryMap = dict[str, list[str]]` |
| GET | `/api/v1/media/group/seasons/{episode_group}` | `require_operation_token("media.episode_group.seasons")` | 剧集组季列表 | path `episode_group:str`；`page`, `count` | `data: list[MediaSeason{id,air_date,episode_count,name,overview,poster_path,season_number,vote_average,order,locked,episodes:list[MediaEpisode]}]` |
| GET | `/api/v1/media/groups/{tmdbid}` | `require_operation_token("media.episode_groups")` | TMDB 剧集组列表 | path `tmdbid:int`；`page`, `count` | `data: list[MediaEpisodeGroup{description, episode_count, group_count, id, name, network?, type}]` |
| GET | `/api/v1/media/seasons` | `require_operation_token("media.seasons")` | 媒体季列表 | query `media_source?, media_id?, title?, year?, season?:int, page, count` | `data: list[MediaSeason]` |
| GET | `/api/v1/media/{media_id}` | `require_operation_token("media.detail")` | 媒体详情 | path `media_id:str`；query `media_source:MediaSource`（必填）, `type_name:str`（必填） | `data: MediaDetailResult = MediaInfo \| MusicInfo`（`MediaDetailResult` 判别联合，`app/schemas/context.py:532-539`） |

核心字段与关键行为：识别端点返回 `Context`（`app/schemas/context.py:450+`），`meta_info` 为 `MetaInfo|MusicMeta`，`media_info` 为 `MediaInfo|MusicInfo`，识别失败返回空 `MediaInfo()`；`/recognize_file` 从 `path` 解析文件元数据；`/search` 按 `type` 分派媒体/合集/人物/音乐（`media.py:455-525`）；`/source` 列出插件与内置数据源；`/scrape/{storage}` 以 `FileItem` 描述待刮削文件并可用 `episode_group` 指定 TMDB 剧集组；`/seasons` 与 `/{media_id}` 依赖 `media_source` 枚举（`themoviedb,douban,bangumi,anilist,imdb,tvdb,musicbrainz,theaudiodb,doubanmusic` 及插件动态来源，`app/schemas/types.py:114-137`）。

#### 1.1.13 classification（媒体分类策略）

职责：媒体分类策略的读取/校验/发布/回滚、字段目录、只读预览与历史影响分析（`app/api/endpoints/classification.py:1-415`）。挂载前缀 `/api/v1/media/classification`（`routers.py:87`）。端点数：**8**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/media/classification/policy` | `get_current_active_user_async` | 读取当前媒体分类策略（或内置模板） | query `template?:str`（`"default"` 读取内置草稿，其余值 400） | `data: ClassificationPolicy`（完整策略文档；`success/message` 包装由 ResponseAPIRoute 生成） |
| PUT | `/api/v1/media/classification/policy` | `get_current_active_superuser_async` | 以 CAS revision 校验并发布完整策略 | body `ClassificationPolicyPublishRequest{expected_revision:int(≥0), policy:ClassificationPolicy}` | `data: ClassificationPolicy`；冲突 409 `ClassificationRevisionConflict{code:"classification_revision_conflict", expected_revision, current_revision}`；校验失败 422 `ClassificationValidationResult` |
| GET | `/api/v1/media/classification/fields` | `get_current_active_user_async` | 分类字段目录与结构限制 | — | `data: ClassificationFieldCatalog{fields:list[ClassificationFieldDefinition], retired_fields:list[...], limits:ClassificationPolicyLimits}` |
| POST | `/api/v1/media/classification/validate` | `get_current_active_superuser_async` | 校验策略草稿（不保存） | body `ClassificationPolicyValidateRequest{policy:ClassificationPolicy}` | `data: ClassificationValidationResult{valid:bool, issues:list[ClassificationValidationIssue]}` |
| POST | `/api/v1/media/classification/preview` | `get_current_active_user_async` | 对显式事实或选中媒体只读预览分类 | body `ClassificationPreviewRequest{input: {kind:"facts", facts:ClassificationFacts} \| {kind:"media", media:dict}, policy?:ClassificationPolicy}` | `data: ClassificationEvaluation{facts:ClassificationFacts, result:ClassificationResult, trace:list[ClassificationRuleTrace], warnings:list[ClassificationEvaluationWarning]}` |
| POST | `/api/v1/media/classification/impact` | `get_current_active_superuser_async` | 比较活动策略与草稿对样本的影响 | body `ClassificationImpactRequest{expected_revision:int(≥1), policy:ClassificationPolicy, sample_limit=100(1..200), example_limit=20(0..50), samples:list[ClassificationFacts](≤200)}` | `data: ClassificationImpactAnalysis{estimated:true, sampled_at, sample_source, baseline_revision, candidate_revision, requested_limit, scanned_count, skipped_count, unresolved_count, truncated, sample_count, changed_count, unchanged_count, category_changed_count, path_only_changed_count, rule_changed_only_count, became_fallback_count, partial_count, degraded_count, previous_categories, candidate_categories, groups, changes, warnings}` |
| GET | `/api/v1/media/classification/history` | `get_current_active_superuser_async` | 读取媒体分类策略历史 | — | `data: ClassificationPolicyHistory{active_revision:int(≥1), items:list[ClassificationPolicy](≤10，从新到旧且不含活动策略)}` |
| POST | `/api/v1/media/classification/rollback/{revision}` | `get_current_active_superuser_async` | 把历史策略发布为新 revision | path `revision:int`；body `ClassificationPolicyRollbackRequest{expected_revision:int(≥1)}` | `data: ClassificationPolicyRollbackResult{restored_from_revision:int(≥1), policy:ClassificationPolicy}`；revision 不存在 404 |

关键行为：策略发布/回滚使用 `expected_revision` CAS 并发控制（`classification.py:244-268,388-415`）；校验失败返回 422 结构化 `ClassificationValidationResult`（`classification.py:200-214`）；预览输入可为标准事实或媒体搜索结果（`app/schemas/category.py:638-661`）；影响分析明确标记 `estimated=true`，只做有界样本估算（`app/schemas/category.py:707-762`）。

#### 1.1.14 tmdb（TMDB 查询与识别缓存）

职责：TMDB 识别缓存查看/删除/清理，以及 TMDB 季、相似、推荐、合集、演职人员与季集查询（`app/api/endpoints/tmdb.py:1-292`）。挂载前缀 `/api/v1/tmdb`。端点数：**11**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/tmdb/cache` | `get_current_active_superuser_async` | 查询 TMDB 识别缓存 | — | `data: TmdbRecognitionCacheData{count, recognized, unrecognized, shared_recognized, shared_recognize_enabled, data:list[TmdbRecognitionCacheItem{key,tmdb_id,title,year,media_type,poster_path,backdrop_path}]}` |
| DELETE | `/api/v1/tmdb/cache/{cache_key:path}` | `get_current_active_superuser_async` | 删除单条识别缓存 | path `cache_key:str`（路径参数） | `data: null` |
| DELETE | `/api/v1/tmdb/cache` | `get_current_active_superuser_async` | 清空 TMDB 识别缓存 | — | `data: null` |
| GET | `/api/v1/tmdb/seasons/{tmdbid}` | `verify_token` | TMDB 季列表 | path `tmdbid:int`；`page`, `count` | `data: list[TmdbSeason{air_date, episode_count, name, overview, poster_path, season_number, vote_average}]` |
| GET | `/api/v1/tmdb/similar/{tmdbid}/{type_name}` | `verify_token` | 相似媒体 | path `tmdbid:int, type_name:str`；query `page=1, count=20` | `data: list[MediaInfo]` |
| GET | `/api/v1/tmdb/recommend/{tmdbid}/{type_name}` | `verify_token` | 推荐媒体 | path `tmdbid:int, type_name:str`；query `page=1, count=20` | `data: list[MediaInfo]` |
| GET | `/api/v1/tmdb/collection/{collection_id}` | `verify_token` | 合集详情 | path `collection_id:int`；query `page=1, count=20` | `data: list[MediaInfo]` |
| GET | `/api/v1/tmdb/credits/{tmdbid}/{type_name}` | `verify_token` | 演职人员 | path `tmdbid:int, type_name:str`；query `page=1` | `data: list[MediaPerson]` |
| GET | `/api/v1/tmdb/person/{person_id}` | `verify_token` | 人物详情 | path `person_id:int` | `data: MediaPerson` |
| GET | `/api/v1/tmdb/person/credits/{person_id}` | `verify_token` | 人物参与作品 | path `person_id:int`；query `page=1` | `data: list[MediaInfo]` |
| GET | `/api/v1/tmdb/{tmdbid}/{season}` | `require_operation_token("media.episode_schedule")` | TMDB 季所有集 | path `tmdbid:int, season:int`；query `episode_group?:str`, `page`, `count` | `data: list[TmdbEpisode{air_date, episode_number, episode_type, id, name, overview, runtime, season_number, still_path, vote_average, crew?, guest_stars?}]` |

关键行为：识别缓存统计/明细模型见 `app/schemas/tmdb.py:88-102`；`/cache/{cache_key:path}` 支持含斜杠的缓存键；季集查询可传 `episode_group` 按剧集组顺序返回（`tmdb.py:279-292`）。

#### 1.1.15 douban（豆瓣查询）

职责：豆瓣人物、演职、推荐、短评、影评及 TMDB→豆瓣匹配与详情查询（`app/api/endpoints/douban.py:1-235`）。挂载前缀 `/api/v1/douban`。端点数：**8**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/douban/person/{person_id}` | `verify_token` | 豆瓣人物详情 | path `person_id:int` | `data: MediaPerson` |
| GET | `/api/v1/douban/person/credits/{person_id}` | `verify_token` | 人物参与作品 | path `person_id:int`；query `page=1` | `data: list[MediaInfo]` |
| GET | `/api/v1/douban/credits/{doubanid}/{type_name}` | `verify_token` | 豆瓣演职人员 | path `doubanid:str, type_name:str`；`page`, `count` | `data: list[MediaPerson]` |
| GET | `/api/v1/douban/recommend/{doubanid}/{type_name}` | `verify_token` | 豆瓣推荐媒体 | path `doubanid:str, type_name:str`；query `page=1, count=20` | `data: list[MediaInfo]` |
| GET | `/api/v1/douban/interests/{doubanid}/{type_name}` | `verify_token` | 豆瓣短评 | path `doubanid:str, type_name:str`；query `start=0, count=20` | `data: MediaCommentPage{start, count, total, items:list[MediaComment]}` |
| GET | `/api/v1/douban/reviews/{doubanid}/{type_name}` | `verify_token` | 豆瓣影评 | path `doubanid:str, type_name:str`；query `start=0, count=20` | `data: MediaReviewPage{start, count, total, items:list[MediaReview]}` |
| GET | `/api/v1/douban/match/{tmdbid}/{type_name}` | `verify_token` | 按 TMDB ID 匹配豆瓣 ID | path `tmdbid:str, type_name:str` | `data: MediaCommentTarget{douban_id?:str}` |
| GET | `/api/v1/douban/{doubanid}` | `verify_token` | 查询豆瓣详情 | path `doubanid:str` | `data: MediaInfo`（识别失败返回空 `MediaInfo`） |

关键行为：`MediaCommentPage`/`MediaReviewPage`/`MediaCommentTarget` 见 `app/schemas/comment.py`；`/{doubanid}` 通过 `DoubanChain().async_douban_info` 构造 `MediaInfo(douban_info=...)`（`douban.py:225-235`）。

#### 1.1.16 site（站点配置、认证、数据与搜索浏览）

职责：站点 CRUD、批量优先级、Cookie 更新/直接保存、CookieCloud 同步与重置、站点连通性测试、图标/分类/资源/域名查询、用户数据统计、RSS 站点、认证站点、域名映射与支持站点（`app/api/endpoints/site.py:1-950`）。挂载前缀 `/api/v1/site`。端点数：**30**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/site/` | `require_web_operation_async("site.list")` | 所有站点（管理员全量，其他用户启用选项） | `page`, `count` | `data: list[SiteOption{id,name,is_active} \| Site{id,name,domain,url,pri,rss,cookie,ua,apikey,token,proxy,filter,render,public,note,timeout,limit_interval,limit_count,limit_seconds,is_active,downloader}]`；`X-Total-Count` |
| GET | `/api/v1/site/agent` | `require_web_operation_async("site.list")` | 查询 Agent 可用站点 | query `status="all"`（active\|inactive\|all）, `name?`, `page`, `count` | `data: list[JsonObject]`；`X-Total-Count` |
| GET | `/api/v1/site/media/{media_type}` | `require_web_operation_async("site.searchable")` | 按媒体类型获取可搜索站点 | path `media_type:str`；`page`, `count` | `data: list[SiteOption \| Site]`；`X-Total-Count` |
| POST | `/api/v1/site/` | `require_web_operation_async("site.add")` | 新增站点 | body `Site{name,domain,url,pri,rss,cookie,ua,apikey,token,proxy,filter,render,public,note,timeout,limit_interval,limit_count,limit_seconds,is_active,downloader}` | `data: null` |
| PUT | `/api/v1/site/` | `require_web_operation_async("site.update")` | 更新站点（受托管理员脱敏字段保留） | body `Site`（同上；非超管回传脱敏空凭据时保留原 cookie/apikey/token/rss） | `data: null` |
| GET | `/api/v1/site/cookiecloud` | `get_current_active_superuser_async` | CookieCloud 同步（兼容入口，deprecated，include_in_schema=false） | — | `data: null` |
| POST | `/api/v1/site/cookiecloud` | `get_current_active_superuser_async` | 运行 CookieCloud 同步站点信息 | — | `data: null`；`message="CookieCloud同步任务已启动！"` |
| GET | `/api/v1/site/reset` | `get_current_active_superuser_async` | 重置站点（兼容入口，deprecated，include_in_schema=false） | — | `data: null` |
| POST | `/api/v1/site/reset` | `get_current_active_superuser_async` | 清空所有站点并重新同步 CookieCloud | — | `data: null` |
| POST | `/api/v1/site/priorities` | `require_web_operation_async("site.priorities.update")` | 批量更新站点优先级 | body `list[SitePriorityUpdate{id:int, pri:int}]` | `data: null` |
| POST | `/api/v1/site/cookie/{site_id}` | `require_web_operation("site.cookie.update")` | 用用户名密码更新站点 Cookie&UA | path `site_id:int`；body `SiteCookieUpdate{username:str, password:str, code?:str}` | `data: null` |
| POST | `/api/v1/site/cookie/{site_id}/set` | `require_web_operation_async("site.cookie.set")` | 直接保存浏览器 Cookie&UA | path `site_id:int`；body `SiteCookieSet{cookie:str, ua?:str}` | `data: null` |
| GET | `/api/v1/site/cookie/{site_id}` | `require_web_operation("site.cookie.update")` | 用查询参数用户名密码更新 Cookie&UA | path `site_id:int`；query `username:str, password:str, code?:str` | `data: null` |
| POST | `/api/v1/site/userdata/{site_id}` | `require_web_operation("site.userdata.refresh")` | 刷新站点用户数据 | path `site_id:int` | `data: SiteUserData{domain,name,username,userid,user_level,join_at,bonus,upload,download,ratio,seeding,leeching,seeding_size,leeching_size,seeding_info,message_unread,message_unread_contents,err_msg,updated_day,updated_time}` |
| GET | `/api/v1/site/userdata/latest` | `require_web_operation_async("site.userdata.latest")` | 最新站点用户数据 | `page`, `count` | `data: list[SiteUserData]`；`X-Total-Count` |
| GET | `/api/v1/site/userdata/{site_id}` | `require_web_operation_async("site.userdata")` | 站点用户数据历史 | path `site_id:int`；query `workdate?:str`, `latest_seeding_only=false`, `page`, `count` | `data: list[SiteUserData]` |
| GET | `/api/v1/site/test/{site_id}` | `require_web_operation("site.test")` | 站点连接测试 | path `site_id:int` | `data: null`；`success/message` 为连通性与登录状态结果 |
| GET | `/api/v1/site/icon/{site_id}` | `require_web_operation_async("site.list")` | 站点图标 | path `site_id:int` | `data: SiteIconData{icon:str}`（base64 或 URL） |
| GET | `/api/v1/site/category/{site_id}` | `require_web_operation_async("site.category")` | 站点分类 | path `site_id:int`；`page`, `count` | `data: list[SiteCategory{id:int\|str, cat?, desc?}]` |
| GET | `/api/v1/site/resource/{site_id}` | `require_web_operation_async("site.resource")` | 浏览站点资源 | path `site_id:int`；query `keyword?, mtype?, cat?`（逗号分隔分类 ID）, `page=0`（从 0 起） | `data: list[TorrentInfo]` |
| GET | `/api/v1/site/domain/{site_url}` | `require_web_operation_async("site.get")` | 按域名查询站点 | path `site_url:str` | `data: Site`（脱敏投影） |
| GET | `/api/v1/site/statistic/{site_url:path}` | `require_web_operation_async("site.statistic")` | 单站点统计 | path `site_url:str`（path 参数） | `data: SiteStatistic{domain, success, fail, seconds, lst_state, lst_mod_date, note?}` |
| GET | `/api/v1/site/statistic` | `require_web_operation_async("site.statistics")` | 全部站点统计 | `page`, `count` | `data: list[SiteStatistic]`；`X-Total-Count` |
| GET | `/api/v1/site/rss` | `require_web_operation_async("site.rss")` | RSS 站点列表 | query `media_type?: "music"\|"音乐"`, `page`, `count` | `data: list[SiteOption \| Site]`；`X-Total-Count` |
| GET | `/api/v1/site/auth` | `get_current_active_superuser_async` | 查询可认证站点 | — | `data: JsonObject`（SitesHelper().get_authsites()） |
| POST | `/api/v1/site/auth` | `get_current_active_superuser` | 用户站点认证 | body `SiteAuth{site?:str, params?:dict[str,int\|str]}` | `data: null`；`success/message` 为认证结果 |
| GET | `/api/v1/site/mapping` | `get_current_active_superuser_async` | 站点域名→名称映射 | — | `data: SiteMappingData = dict[str, str]` |
| GET | `/api/v1/site/supporting` | `get_current_active_superuser_async` | 支持的站点列表 | — | `data: JsonObject`（SitesHelper().get_indexsites()） |
| GET | `/api/v1/site/{site_id}` | `require_web_operation_async("site.get")` | 站点详情 | path `site_id:int` | `data: Site`（非管理员脱敏） |
| DELETE | `/api/v1/site/{site_id}` | `require_web_operation_async("site.delete")` | 删除站点 | path `site_id:int` | `data: null` |

关键行为：站点模型见 `app/schemas/site.py:18-43`；请求/响应模型 `SiteCookieUpdate/SiteCookieSet/SiteAuth/SiteUserData/SiteStatistic` 见同文件 `:59-160`。`GET /` 对具备 `site.get` 权限者返回全部（含停用），否则仅启用站点选项（`site.py:162-173`）；`PUT /` 对非超管移除空的 `cookie/apikey/token/rss` 以保留原值且不允许改 origin（`site.py:295-307`）；`/resource/{site_id}` 分页沿用从 0 开始的站点侧约定（`site.py:702-748`）；`/statistic/{site_url:path}` 支持域名含斜杠；`/reset` 与 `/cookiecloud` 通过后台任务登记器异步触发调度器。

#### 1.1.17 search（媒体/字幕资源搜索）

职责：按标题、媒体 ID 或字幕关键词搜索站点资源，提供 SSE 渐进式流、一次性结果、最近搜索上下文与 AI 推荐（`app/api/endpoints/search.py:1-967`）。挂载前缀 `/api/v1/search`。端点数：**11**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/search/last` | `require_operation_token("search.results")` | 查询上次搜索结果 | `page`, `count` | `data: list[Context]` |
| GET | `/api/v1/search/last/context` | `require_operation_token("search.results")` | 查询当前用户最近完成的搜索上下文 | — | `data: SearchLastContextData{params:dict, results:list[Context\|SubtitleInfo], diagnostics?:SearchDiagnostics}` |
| GET | `/api/v1/search/media/{media_id}/stream` | `require_operation_token("search.torrents", resource=True)`（资源 Cookie） | 渐进式精确搜索资源（SSE） | path `media_id:str`；query `media_source:MediaSource, mtype?, area="title", season?, sites?, music_type?, include_candidates=false, manual_paging=false, page=0, source?` | SSE 事件流（原始 StreamingResponse，`response_model=None`） |
| GET | `/api/v1/search/media/{media_id}` | `require_operation_token("search.torrents")` | 精确搜索资源（一次性） | path `media_id:str`；query `media_source:MediaSource, mtype?, area="title", season?, sites?, music_type?, include_candidates=false, page, count` | `data: list[Context]` |
| GET | `/api/v1/search/title/stream` | `require_operation_token("search.title", resource=True)`（资源 Cookie） | 渐进式模糊搜索资源（SSE） | query `keyword?, mtype?, page=0, sites?, manual_paging=false, source?` | SSE 事件流（原始） |
| GET | `/api/v1/search/title` | `require_operation_token("search.title")` | 模糊搜索资源（一次性） | query `keyword?, mtype?, page=0, sites?` | `data: list[Context]` |
| GET | `/api/v1/search/subtitle/title/stream` | `require_operation_token("subtitle.search.title", resource=True)`（资源 Cookie） | 渐进式模糊搜索字幕（SSE） | query `keyword?, page=0, sites?` | SSE 事件流（原始） |
| GET | `/api/v1/search/subtitle/title` | `require_operation_token("subtitle.search.title")` | 模糊搜索字幕（一次性） | query `keyword?, page=0, sites?` | `data: list[SubtitleInfo]` |
| GET | `/api/v1/search/subtitle/media/{media_id}/stream` | `require_operation_token("subtitle.search.media", resource=True)`（资源 Cookie） | 渐进式精确搜索字幕（SSE） | path `media_id:str`；query `media_source:MediaSource, mtype?, season?, episode?, sites?` | SSE 事件流（原始） |
| GET | `/api/v1/search/subtitle/media/{media_id}` | `require_operation_token("subtitle.search.media")` | 精确搜索字幕（一次性） | path `media_id:str`；query `media_source:MediaSource, mtype?, season?, episode?, sites?, page, count` | `data: list[SubtitleInfo]` |
| POST | `/api/v1/search/recommend` | `require_operation_token("search.recommend")` | AI 搜索结果推荐（启动/查询任务） | body `{filtered_indices?: list[int], check_only: bool=false, force: bool=false}`（embed） | `data: SearchRecommendStatusData{status: disabled\|idle\|running\|completed\|error, results: list[int]}`；错误时 `success=false`+message |

核心字段与关键行为：搜索结果条目 `Context`（`app/schemas/context.py:450+`，含 `meta_info/media_info/torrent_info/resource_source/match_source/candidate_recognized/media_info_is_target/match_status/match_reason/confirmed_full_coverage/...`）；SSE 事件模型 `SearchSourcePage{source,site_name,page,can_continue,error}` 与 `SearchDiagnostics`（`version,search_id,scope,searched_sites,stage_counts,rejection_reasons,rule_groups,warnings`）见 `app/schemas/search.py:14-92`。流式搜索必须使用资源 Cookie（`resource=True`），普通访问令牌被拒绝；一次性结果接口接受 `verify_token` 任一凭据。`/recommend` 以 `filtered_indices/check_only/force` 控制推荐任务（`search.py:905-967`）。`/last` 返回上次搜索的原始结果列表，`/last/context` 返回当前用户最近完成的搜索上下文（参数、结果、诊断）。

#### 1.1.18 download（下载任务查询、控制与手动添加）

职责：查询正在下载任务、手动添加资源/艺术家合集/字幕、任务启动/停止/删除/高级属性修改、已有任务识别归类、下载器与可用路径查询（`app/api/endpoints/download.py:1-800`）。挂载前缀 `/api/v1/download`。端点数：**12**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/download/` | `get_current_download_viewer`（`get_current_active_user`） | 正在下载任务（管理员/下载管理看全局，其余看本人） | query `name?:str`, `page`, `count` | `data: list[DownloaderTorrent{downloader,hash,title,site_name,name,year,season_episode,path,size,selected_size,incomplete_files,progress,selected_completed,state,upspeed,dlspeed,tags,save_path,content_path,category,download_limit,upload_limit,ratio_limit,seeding_time_limit,trackers,media?,userid,username,left_time}]` |
| POST | `/api/v1/download/` | `require_web_operation("download.add")` | 添加下载（已识别媒体信息） | body `media_in: MediaInfo\|MusicInfo`, `torrent_in: TorrentInfo`, `downloader?:str`, `save_path?:str`（`Body`） | `data: DownloadAddedData{download_id?:str, requires_confirmation:bool}` |
| POST | `/api/v1/download/artist-collection` | `require_web_operation("download.artist_collection")` | 添加音乐艺术家合集下载 | body `artist_name:str(≥1), artist_id:str(≥1), media_source:MediaSource, torrent_in:TorrentInfo, downloader?:str, save_path?:str` | `data: DownloadAddedData` |
| POST | `/api/v1/download/add` | `require_web_operation("download.add")` | 按种子+媒体身份添加下载（可允许未识别） | body `torrent_in:TorrentInfo, media_source?:MediaSource, media_id?:str, music_type?:MusicTargetEntityType, allow_unrecognized=false, downloader?:str, save_path?:str` | `data: DownloadAddedData`；未识别且未允许时 `success=false, requires_confirmation=true` |
| POST | `/api/v1/download/subtitle` | `require_web_operation("download.add")` | 下载字幕到媒体目录 | body `subtitle_in: SubtitleInfo, media_source:MediaSource, media_id:str, save_path?:str` | `data: SubtitleDownloadData{files: list[str]}` |
| GET | `/api/v1/download/start/{hashString}` | `require_web_operation("download.manage")` | 启动下载任务 | path `hashString:str`；query `name?:str` | `data: null` |
| GET | `/api/v1/download/stop/{hashString}` | `require_web_operation("download.manage")` | 暂停下载任务 | path `hashString:str`；query `name?:str` | `data: null` |
| PATCH | `/api/v1/download/{hashString}` | `require_web_operation_async("download.manage")` | 修改下载任务高级属性 | path `hashString:str`；body `DownloadTaskUpdateRequest{action?: start\|stop, tags?:list[str], downloader?:str, download_limit?:float(KB/s), upload_limit?:float(KB/s), trackers?:list[str], save_path?:str, category?:str, ratio_limit?:float, seeding_time_limit?:int(分钟)}` | `data: DownloadTaskUpdateData{hash, downloader, results:list[DownloadTaskMutationResult{operation,success,message}]}` |
| POST | `/api/v1/download/{hashString}/classify-source` | `require_web_operation_async("download.manage")` | 已有任务识别/归类/根目录重命名 | path `hashString:str`；body `DownloadSourceClassificationRequest{downloader?, execute=false, mode: recognize\|manual="recognize", target_path?, type_name?:电影\|电视剧\|音乐, media_source?, media_id?, music_type?, episode_group?, media_category?, smart_rename=true, expected_current_path?, expected_target_path?, expected_content_path?, expected_root_name?}` | `data: DownloadSourceClassificationData{hash,downloader,mode,recognized,media_type?,media_source?,media_id?,title?,year?,current_save_path,target_save_path,current_content_path?,category?,secondary_categories,current_root_name?,proposed_root_name?,rename_supported,rename_required,changed,executed,relocated,renamed}` |
| GET | `/api/v1/download/clients` | `require_web_operation_async("download.clients")` | 可用下载器列表 | `page`, `count` | `data: list[ServiceClientInfo{name, type}]` |
| GET | `/api/v1/download/paths` | `require_web_operation("download.paths")` | 可用下载路径 | `page`, `count` | `data: list[DownloadDirectory{name, storage, download_path, save_path, priority, media_type, media_category, media_category_id}]` |
| DELETE | `/api/v1/download/{hashString}` | `require_web_operation("download.manage")` | 删除下载任务及其源文件 | path `hashString:str`；query `name?:str` | `data: null` |

核心字段与关键行为：`DownloaderTorrent` 见 `app/schemas/transfer.py:18-66`；`DownloadAddedData/SubtitleDownloadData/DownloadTaskUpdateRequest/DownloadSourceClassificationRequest/Data/DownloadDirectory` 见 `app/schemas/download.py:195-326`。`/add` 在无法识别且 `allow_unrecognized=false` 时返回 `requires_confirmation=true`（`download.py:372-396`）；`classify-source` 默认仅生成计划（`execute=false`），`manual` 模式必须给 `target_path`，`media_id` 必须带 `media_source`（`schemas/download.py:288-298`）；下载任务操作以 `downloader` 实例名与 `hashString` 定位。

#### 1.1.19 torrent（种子缓存与重新识别）

职责：站点种子缓存查询、单条/全部清理、刷新与重新识别（`app/api/endpoints/torrent.py:1-254`）。挂载前缀 `/api/v1/torrent`。端点数：**5**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/torrent/cache` | `get_current_active_superuser_async` | 查询种子缓存 | `page`, `count`, `title?`（不区分大小写包含）, `site?`（精确站点名）, `brief=false`（描述最多 200 字符） | `data: TorrentCacheData{count, sites, data:list[TorrentCacheItem{hash,domain,title,description,size,pubdate,site_name,media_name,media_year,media_type,media_source,media_id,music_type,season_episode,resource_term,enclosure,page_url,poster_path,backdrop_path}], total, site_names}` |
| DELETE | `/api/v1/torrent/cache/{domain}/{torrent_hash}` | `get_current_active_superuser_async` | 删除单条种子缓存 | path `domain:str, torrent_hash:str` | `data: null` |
| DELETE | `/api/v1/torrent/cache` | `get_current_active_superuser_async` | 清空种子缓存 | — | `data: null` |
| POST | `/api/v1/torrent/cache/refresh` | `get_current_active_superuser` | 刷新种子缓存 | — | `data: null` |
| POST | `/api/v1/torrent/cache/reidentify/{domain}/{torrent_hash}` | `get_current_active_superuser_async` | 重新识别种子 | path `domain:str, torrent_hash:str`；query `media_source?:MediaSource, media_id?:str, music_type?:MusicTargetEntityType` | `data: TorrentReidentifyData{media_name?, media_year?, media_type?, media_source?, media_id?, music_type?}` |

关键行为：缓存模型见 `app/schemas/cache.py:9-95`；`/cache` 的 `brief` 仅截断返回描述，缓存 hash 仍基于完整原文（`torrent.py:42-119`）；重新识别可用显式 `media_source+media_id` 纠正身份（`torrent.py:216-254`）。

#### 1.1.20 计数汇总与自查

**端点计数（静态扫描全部 HTTP 方法装饰器，含同一函数叠加的多个装饰器）**

| 域 | 源文件 | 挂载前缀 | 端点数 |
|---|---|---|---|
| auth | `app/api/endpoints/auth.py` | `/api/v1/auth` | 2 |
| login | `app/api/endpoints/login.py` | `/api/v1/login` | 5 |
| user | `app/api/endpoints/user.py` | `/api/v1/user` | 11 |
| mfa | `app/api/endpoints/mfa.py` | `/api/v1/mfa` | 15 |
| authorization | `app/api/endpoints/authorization.py` | `/api/v1/authorization` | 6 |
| settings（内嵌） | `app/api/endpoints/settings.py` | `/api/v1/system` | 6 |
| system（自身） | `app/api/endpoints/system.py` | `/api/v1/system` | 37 |
| module（内嵌） | `app/api/endpoints/module.py` | `/api/v1/system` | 4 |
| identifier（内嵌） | `app/api/endpoints/identifier.py` | `/api/v1/system` | 2 |
| dashboard | `app/api/endpoints/dashboard.py` | `/api/v1/dashboard` | 19 |
| media | `app/api/endpoints/media.py` | `/api/v1/media` | 16 |
| classification | `app/api/endpoints/classification.py` | `/api/v1/media/classification` | 8 |
| tmdb | `app/api/endpoints/tmdb.py` | `/api/v1/tmdb` | 11 |
| douban | `app/api/endpoints/douban.py` | `/api/v1/douban` | 8 |
| site | `app/api/endpoints/site.py` | `/api/v1/site` | 30 |
| search | `app/api/endpoints/search.py` | `/api/v1/search` | 11 |
| download | `app/api/endpoints/download.py` | `/api/v1/download` | 12 |
| torrent | `app/api/endpoints/torrent.py` | `/api/v1/torrent` | 5 |

- 指定 17 个域（auth、login、user、mfa、authorization、settings、system、module、dashboard、media、classification、tmdb、douban、site、search、download、torrent）合计 **206** 个端点。
- 加上同挂 `/api/v1/system` 的 system 内嵌 `identifier` 2 个端点，本部分共覆盖 **208** 个端点。
- 计数方法：对上述源文件做 AST 静态扫描，统计装饰器为 `@router.get/post/put/delete/patch` 的全部路由注册（`site.py` 的 `GET+POST /cookiecloud`、`GET+POST /reset` 各计 2；`/api/v1/system` 下按 `system.py:105-106,1320` 的 `routes.extend` 叠加 settings 6 + module 4 + identifier 2）；再与各小节表格行数逐域核对一致（2+5+11+15+6+6+37+4+2+19+16+8+11+8+30+11+12+5 = 208）。
- 未决/不确定点：`system.py:321` 一带 `get_background_task_registry` 注入与 `GET /site/cookiecloud` 的运行时行为未展开（属实现细节，不影响路径与鉴权）；`app/api/apiv1.py` 的 `api_router` 与生产 `init_routers` 的直接挂载是两条等价装配路径，若后续新增动态路由以 `api_router` 为准需再核对；`/api/v1/system/settings` 的 `data` 为服务层 `JsonObject`，其键随设置合同变化（非固定 Pydantic 模型），精确键集合以 `app/application/settings/service.py` 为准。

### 1.2 P1 域

> 源码快照：`历史只读快照（未随仓库分发）`（只读，git HEAD eba3840）。路径均相对快照根，行号以当前快照为准。

**挂载与统一响应约定**

- v1 根前缀：`API_V1_STR` 默认 `/api/v1`（`app/runtime/config.py:323`）；`init_routers` 以 `f"{api_prefix}{spec.prefix}"` 挂载（`app/startup/initializers/routers.py:70-89`）；`app/api/apiv1.py:9-15` 亦按 `API_V1_ROUTER_SPECS` 的 `prefix` 聚合（供兼容入口）。
- 本部分涉及前缀：`subscribe.router` → `/subscribe`（`app/api/routers.py:83`）；`subexecution.router` → `/subscribe`（同前缀、独立 router，`app/api/routers.py:84`）；`history.router` → `/history`（`:91`）；`storage.router` → `/storage`（`:107`）；`transfer.router` → `/transfer`（`:108`）；`mediaserver.router` → `/mediaserver`（`:109`）。
- `submaintenance` 未登记在 `routers.py`；其 `router` 在 `app/api/endpoints/subscribe.py:41-50` 导入，并在 `app/api/endpoints/subscribe.py:121` 通过 `router.routes.extend(subscribe_maintenance_router.routes)` 并入 subscribe router，因此最终前缀同为 `/api/v1/subscribe`；这 10 个方法路由在 subscribe 自有路由之前注册（含 `/{subscribe_id}` 之前，避免 `/search` 等静态路径被动态段吞掉）。
- `transferhistory` 未登记、未定义 `router`，本部分计 0 个端点（详见 1.2.5）。
- 统一响应：这些模块使用 `ResponseAPIRouter`（`route_class=ResponseAPIRoute`，`app/api/response.py:535-545`）。普通 JSON 端点无论 `response_model` 声明为 `T` 还是 `Response[T]`，运行时/OpenAPI 生效形态均为 `Response[T]` = `{success: bool, message: str="", data: T 或 null}`（`app/schemas/response.py:15-38`；自动包装见 `app/api/response.py:156-245,270-285,499-534`）。下文响应列统一写生效后的 `Response[data类型]`；`StreamingResponse`/`FileResponse`/`image/jpeg` 等原生响应与显式 `response_model=None` 的流式端点除外。
- 兼容分页：`ResponseAPIRoute` 对列表型响应且 `page`/`count` 默认均为 `None` 的 GET 路由，在请求显式携带 `page` 或 `count` 时自动对 `data` 切片，并写 `X-Total-Count`/`X-Result-Count`/`X-Page`/`X-Page-Size` 响应头（`app/api/response.py:175-227,382-468`）；由业务层显式写总数的端点（`openapi_extra` 声明集合总数）不再自动切片。表中 `CompatiblePageParam/CompatibleCountParam` 即该兼容分页参数（`app/api/response.py:89-109`）；`PositivePageParam/PositiveCountParam` 为强校验正整数版本（`:110-122`）。
- 错误响应：默认 400/401/403/404/409/500 为 `Response[None]`，422 为 `Response[list[ValidationIssue]]`（`ValidationIssue{location: list[str 或 int], message: str, error_type: str}`，`app/api/response.py:24-35`、`app/schemas/response.py:50-57`）。

#### 1.2.1 订阅（subscribe）

订阅域负责订阅的列表/详情/日历、创建与更新、按媒体身份查找与删除、订阅历史、热门与分享/复用/Follow、旧订阅归属确认。源码：`app/api/endpoints/subscribe.py:247-1192`（router 与 extend 见 `:120-121`）；前缀 `/api/v1/subscribe`（`app/api/routers.py:83`）。**端点数：26**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/subscribe/` | `require_web_operation_async("subscription.list")` | 查询所有订阅（分页，附执行状态） | query：`page?: int`、`count?: int`（Compatible，1..200） | `Response[List[Subscribe]]`；响应头 `X-Total-Count` |
| GET | `/api/v1/subscribe/calendar` | `require_web_permission("subscribe","subscribe.calendar")` | 查询日期窗口内的订阅日历 | query：`start: date`（含）、`end: date`（不含；0<跨度≤93 天）、`page: int=1`、`count: int=50`（≤200） | `Response[SubscribeCalendarPage]`；data：`items: list[SubscribeCalendarEvent]`、`total: int` |
| GET | `/api/v1/subscribe/list` | `verify_apitoken`（API_TOKEN） | 查询所有用户订阅（API_TOKEN） | query：`page?: int`、`count?: int`（Compatible） | `Response[List[Subscribe]]`；响应头 `X-Total-Count` |
| POST | `/api/v1/subscribe/` | `require_subscribe_operation("subscription.add")` | 新增订阅 | body `Subscribe`：`name?,year?,type?,keyword?,media_source?,media_id?,season?,music_type?,total_tracks?,search_interval?,filter?,include?,exclude?,quality?,resolution?,effect?,audio_quality?,audio_format?,min_bitrate?,min_bit_depth?,min_sample_rate?,total_episode?,start_episode?,sites?: list[int],downloader?,best_version?,best_version_full?,save_path?,custom_words?,media_category_id?,media_category?,episode_group?,filter_groups?: list[str],episode_priority?: dict[str,int]` 等 | `Response[IdData]`；data：`id: int 或 str 或 null` |
| PUT | `/api/v1/subscribe/` | `require_subscribe_operation("subscription.update")` | 更新订阅（仅显式提交字段生效） | body `Subscribe`：必须含 `id`；可改字段同上；`media_source/media_id` 需成对；`username` 由服务端回写，扩大 `total_episode` 时 `lack_episode` 由服务端同步调整；`PUBLIC_WRITE_EXCLUDED_FIELDS` 中的运行字段忽略提交 | `Response[null]`；不存在/无权时 `success=false`+message（HTTP 200） |
| PUT | `/api/v1/subscribe/status/{subid}` | `require_web_operation_async("subscription.status.update")` | 更新订阅状态 | path `subid: int`；query `state: str`（R/P/S） | `Response[null]` |
| GET | `/api/v1/subscribe/media/{media_id}` | `require_web_operation_async("subscription.find")` | 按媒体身份查询订阅 | path `media_id: str`；query `media_source: MediaSource`（必填）、`season?: int`、`title?: str`、`year?: str`、`mtype?: MediaType`、`music_type?: str`、`episode_group?: str` | `Response[Subscribe]`；未命中返回空 `Subscribe` |
| DELETE | `/api/v1/subscribe/media/{media_id}` | `require_web_operation_async("subscription.delete_by_media")` | 按任意数据源 ID 删除订阅 | path `media_id: str`；query `media_source: MediaSource`（必填）、`season?: int`、`music_type?: str` | `Response[null]` |
| POST | `/api/v1/subscribe/seerr` | 手动校验 `Authorization` 头等于配置的 `api_token` + `validate_api_credential_identity`（无 Depends） | OverSeerr/Jellyseerr 通知订阅 | header `Authorization: str`；JSON body：`notification_type`（MEDIA_APPROVED/MEDIA_AUTO_APPROVED）、`subject`、`media.media_type`、`media.tmdbId`、`request.requestedBy_username`、`extra[name="Requested Seasons"].value` | `Response[null]`；不支持的通知类型返回 `success=false` |
| GET | `/api/v1/subscribe/history/{mtype}` | `require_web_operation_async("subscription.history")` | 查询订阅历史 | path `mtype: str`；query `page: int=1`、`count: int=30`（Positive） | `Response[List[Subscribe]]`；响应头 `X-Total-Count` |
| DELETE | `/api/v1/subscribe/history/{history_id}` | `require_web_operation_async("subscription.history.delete")` | 删除订阅历史 | path `history_id: int` | `Response[SubscribeDeletionResult]`；data：`status:"deleted"`；404/403 为 HTTP 异常 |
| GET | `/api/v1/subscribe/popular` | `require_operation_token("subscription.popular")` | 热门订阅（基于用户共享统计） | query `stype: str`（必填）、`page?: int=1`、`count?: int=30`、`min_sub?: int`、`genre_id?: int`、`min_rating?: float`、`max_rating?: float`、`sort_type?: str` | `Response[List[MediaInfo]]`；每项含 `type,media_source,media_id,title,year,season,overview,vote_average,poster_path,backdrop_path,popularity` 等 |
| GET | `/api/v1/subscribe/user/{username}` | `require_web_operation_async("subscription.user.list")` | 查询指定用户订阅（非管理员仅本人） | path `username: str`；query `page?: int`、`count?: int`（Compatible） | `Response[List[Subscribe]]`；响应头 `X-Total-Count` |
| GET | `/api/v1/subscribe/files/{subscribe_id}` | `require_web_operation("subscription.files")` | 订阅相关文件信息（按集归组） | path `subscribe_id: int` | `Response[SubscrbieInfo]`；data：`subscribe: Subscribe`、`episodes: dict[int, SubscribeEpisodeInfo]` |
| POST | `/api/v1/subscribe/share` | `require_web_operation_async("subscription.share")` | 分享订阅 | body `SubscribeShare`：`subscribe_id,share_title,share_comment,share_user`（业务必填判断），其余字段见下 | `Response[null]` |
| DELETE | `/api/v1/subscribe/share/{share_id}` | `get_current_active_manage_user_async` | 删除分享 | path `share_id: int` | `Response[null]` |
| POST | `/api/v1/subscribe/fork` | `require_web_operation_async("subscription.fork")` | 复用订阅分享 | body `SubscribeShare`（`id` 作为分享 ID；其余字段过滤为 `Subscribe` 字段后创建） | `Response[IdData]`；data：`id` |
| GET | `/api/v1/subscribe/follow` | `get_current_active_manage_user_async` | 查询已 Follow 的订阅分享人 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[str]]`；data 为分享人 UID 列表 |
| POST | `/api/v1/subscribe/follow` | `get_current_active_manage_user_async` | Follow 订阅分享人 | query `share_uid?: str` | `Response[null]` |
| DELETE | `/api/v1/subscribe/follow` | `get_current_active_manage_user_async` | 取消 Follow 订阅分享人 | query `share_uid?: str` | `Response[null]` |
| GET | `/api/v1/subscribe/shares` | `require_operation_token("subscription.shares")` | 查询分享的订阅 | query `name?: str`、`page?: int=1`、`count?: int=30`、`genre_id?: int`、`min_rating?: float`、`max_rating?: float`、`sort_type?: str` | `Response[List[SubscribeShare]]` |
| GET | `/api/v1/subscribe/share/statistics` | `require_operation_token("subscription.share.statistics")` | 查询订阅分享统计 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[SubscribeShareStatistics]]`；每项 `share_user,share_count,total_reuse_count` |
| GET | `/api/v1/subscribe/ownership/accounts` | `_subscription_ownership_admin`（网页登录超级管理员） | 查询订阅归属可选账号 | query `page?: int`、`count?: int`（函数内切片） | `Response[list[SubscriptionOwnerAccount]]`；每项 `id:int,name:str,revision:str`；响应头 `X-Total-Count` |
| PUT | `/api/v1/subscribe/ownership/{kind}/{record_id}` | `_subscription_ownership_admin` | 确认旧媒体订阅归属 | path `kind: "active" 或 "history"`、`record_id: int`；body `SubscriptionOwnershipConfirmation`：`revision: str(64 hex),account_id: int,account_revision: str(64 hex)` | `Response[null]`；目标账号失效/记录变化/冲突返回 409 |
| GET | `/api/v1/subscribe/{subscribe_id}` | `require_web_operation_async("subscription.get")` | 订阅详情 | path `subscribe_id: int` | `Response[Subscribe]`；不存在/无权返回空 `Subscribe` |
| DELETE | `/api/v1/subscribe/{subscribe_id}` | `require_web_operation_async("subscription.delete")` | 删除订阅 | path `subscribe_id: int` | `Response[SubscribeDeletionResult]`；data：`status:"deleted"`；404/403 为 HTTP 异常 |

**核心字段说明/关键行为**

- `Subscribe`（`app/schemas/subscribe.py:185-345`）：`id,name,year,type,search_interval(1..8760),last_search,keyword,media_source,media_id,music_type,total_tracks,completed_tracks,season,poster,backdrop,vote,description,filter,include,exclude,quality,resolution,effect,audio_quality,audio_format,min_bitrate,min_bit_depth,min_sample_rate,total_episode,start_episode,lack_episode,completed_episode,note:list[int],state,last_update,username,ownership_revision,ownership_pending,sites:list[int],downloader,best_version,best_version_full,current_priority,current_audio_format,current_bitrate,current_bit_depth,current_sample_rate,episode_priority:dict[str,int],save_path,search_imdbid,date,custom_words,media_category_id,media_category,classification_rule_id,classification_policy_revision,classification_source,filter_groups:list[str],episode_group,execution_status`。`PUBLIC_WRITE_EXCLUDED_FIELDS`（`:201-209`）禁止公共创建/更新写入 `id,poster,backdrop,vote,description,lack_episode,completed_episode,completed_tracks,note,state,last_update,username,current_priority,episode_priority,date,current_audio_format,current_bitrate,current_bit_depth,current_sample_rate,classification_rule_id,classification_policy_revision,classification_source,execution_status,last_search,ownership_pending,ownership_revision`；`completed_episode` 为派生值（`:319-329`）。
- `SubscriptionExecutionStatus`（`app/schemas/subscribe.py:122-139`）：`state,phase,updated_at,source,batch_id,task_id,current_site_id,next_run_at,error,can_cancel,submitted_count`。
- `SubscribeCalendarPage`（`app/schemas/calendar.py:62-68`）：`items: list[SubscribeCalendarEvent]`、`total:int`；event（`:46-60`）含 `date,episodes:[{episode_number,name}],runtime,subscribe:{id,name,type,year,media_source,media_id,season,poster,start_episode,total_episode,lack_episode,completed_episode,note,best_version,episode_priority,last_update}`。
- `SubscribeShare`（`app/schemas/subscribe.py:347-387`）：`id,subscribe_id,share_title,share_comment,share_user,share_uid,name,year,type,keyword,media_source,media_id,music_type,total_tracks,season,poster,backdrop,vote,description,include,exclude,quality,resolution,effect,audio_quality,audio_format,min_bitrate,min_bit_depth,min_sample_rate,total_episode,date,custom_words,media_category_id,media_category,episode_group,count`。
- `SubscrbieInfo`（`app/schemas/subscribe.py:436-445`）：`subscribe: Subscribe`、`episodes: dict[int, SubscribeEpisodeInfo]`；`SubscribeEpisodeInfo`（`:424-433`）为 `title,description,backdrop,download:list[{torrent_title,site_name,downloader,hash,file_path}],library:list[{storage,file_path,server,server_type,itemid}]`。
- `SubscribeShareStatistics`（`:390-397`）：`share_user,share_count,total_reuse_count`；`SubscribeDeletionResult`（`:448-453`）：`status:"deleted"`；`SubscriptionOwnerAccount`（`app/application/subscription/ownership.py:18-30`）：`id:int,name:str,revision:str`，`SubscriptionRecordKind = "active" 或 "history"`（`:14`）。
- 鉴权细节：`require_subscribe_operation`（`app/api/dependencies/auth.py:383-409`）额外读取 body `type` 复核电影/电视/音乐功能开关；`_subscription_ownership_admin`（`app/api/endpoints/subscribe.py:1091-1100`）要求超级管理员、本地账号且必须带网页登录 Bearer（拒绝渠道令牌）；`get_current_active_manage_user_async` 见 `auth.py:449-455`（`manage` 权限或超级管理员）。

#### 1.2.2 订阅执行记录（subexecution）

订阅执行域提供订阅业务活动流（游标/日期过滤）、搜索批次状态查询与取消、单订阅执行日志查看/下载；独立 router 与 subscribe 同挂 `/api/v1/subscribe`（`app/api/routers.py:84`）。源码：`app/api/endpoints/subexecution.py:42-338`。**端点数：7**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/subscribe/{subscription_id}/activity` | `get_current_active_user_async`（任意激活用户；仓储按 owner 校验） | 查看订阅业务活动（游标分页） | path `subscription_id: int`（≥1）；query `history: bool=false`、`kind?: "created"/"updated"/"status"/"completed"/"refresh"/"search"`、`days?: int`（1..365）、`since?: datetime`、`until?: datetime`（须成对、带时区、until>since、不可与 days 同用）、`before?: str`（1..64 游标）、`limit: int=30`（1..100） | `Response[SubscriptionActivityPage]`；data：`items: list[SubscriptionActivityEvent]`、`next_cursor?: str`、`supports_date_filter: bool` |
| GET | `/api/v1/subscribe/{subscription_id}/activity/{event_id}` | `get_current_active_user_async`（按 owner 校验） | 查看订阅活动详情 | path `subscription_id: int`（≥1）、`event_id: str`（1..64）；query `history: bool=false` | `Response[SubscriptionActivityEvent]`；`event_id,kind,source,status,started_at,finished_at,counts:dict[str,int],details:dict,details_loaded:bool` |
| GET | `/api/v1/subscribe/execution/batches` | `require_web_operation_async("subscription.execution.list")` | 查看最近订阅搜索批次 | query `limit: int=10` | `Response[List[SubscriptionBatchStatus]]`；字段见下 |
| GET | `/api/v1/subscribe/execution/batches/{batch_id}` | `require_web_operation_async("subscription.execution.get")` | 查看一次订阅搜索 | path `batch_id: str` | `Response[SubscriptionBatchStatus]`；不存在 404 |
| PUT | `/api/v1/subscribe/execution/batches/{batch_id}/cancel` | `require_web_operation_async("subscription.execution.cancel")` | 停止一次订阅搜索 | path `batch_id: str` | `Response[null]`；`success=false` 表示未找到或已结束不可停止 |
| GET | `/api/v1/subscribe/{subscription_id}/logs` | `verify_resource_token`（资源 Cookie；按 owner 校验） | 查看单个订阅执行日志（SSE/纯文本） | path `subscription_id: int`（>0）；query `length: int=100`（-1..600；-1 返回全文 `text/plain`，否则 `text/event-stream`） | 原生 `StreamingResponse` 或 `Response`；非统一包装；`text/event-stream`/`text/plain` |
| GET | `/api/v1/subscribe/{subscription_id}/logs/download` | `verify_resource_token`（按 owner 校验） | 下载单个订阅日志（zip，含滚动备份） | path `subscription_id: int`（>0） | 原生 `Response`（`application/zip`）；非统一包装 |

**核心字段说明/关键行为**

- `SubscriptionBatchStatus`（`app/schemas/subscribe.py:142-169`）：`batch_id,source,state,phase,total_count,processed_count,finished_count,failed_count,cancelled_count,created_at,updated_at,download_counts:dict[str,int],downloads:list[dict],downloads_omitted:int,rejected_count:int,rejection_reasons:dict[str,int],skipped_count:int,current_subscription_id,current_site_id,error,can_cancel:bool`。
- `SubscriptionActivityEvent`（`app/schemas/subscribe.py:17-31`）：`event_id,kind,source,status,started_at,finished_at,counts:dict[str,int],details:dict,details_loaded:bool`；`SubscriptionActivityPage`（`:33-40`）：`items,next_cursor,supports_date_filter`。
- 日志查看/下载只允许访问归属订阅：`_authorize_subscription_logs`（`app/api/endpoints/subexecution.py:251-265`）先按 `subscription_id` 取订阅并校验 owner/管理员；下载由 `_build_log_zip_response(f"subscriptions/{subscription_id}", runtime, allow_empty=True)` 生成，客户端不能指定路径（`:326-338`）。

#### 1.2.3 订阅维护（submaintenance）

订阅维护域提供刷新、重置、TMDB 信息刷新与手工搜索命令；未在 `routers.py` 登记，经 `app/api/endpoints/subscribe.py:121` 并入 subscribe router，最终前缀 `/api/v1/subscribe`。源码：`app/api/endpoints/submaintenance.py:90-238`。**端点数：10**（5 条路径各叠加 GET+POST；GET 为 `deprecated=True, include_in_schema=False` 兼容入口，POST 为现行入口）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/subscribe/refresh` | `get_current_active_user` + 函数内要求 superuser | 刷新订阅（兼容入口，deprecated，隐藏于 OpenAPI） | query `type?: MediaType` | `Response[null]`；非超管返回 `success=false,message="订阅不存在"` |
| POST | `/api/v1/subscribe/refresh` | `get_current_active_user` + 函数内要求 superuser | 刷新订阅 | query `type?: MediaType` | `Response[null]`；非超管返回 `success=false,message="订阅不存在"` |
| GET | `/api/v1/subscribe/reset/{subid}` | `require_web_operation_async("subscription.reset")` | 重置订阅（兼容入口，deprecated） | path `subid: int` | `Response[null]` |
| POST | `/api/v1/subscribe/reset/{subid}` | `require_web_operation_async("subscription.reset")` | 重置订阅 | path `subid: int` | `Response[null]` |
| GET | `/api/v1/subscribe/check` | `get_current_active_user` + 函数内要求 superuser | 刷新订阅 TMDB 信息（兼容入口，deprecated） | query `type?: MediaType` | `Response[null]`；非超管返回 `success=false,message="订阅不存在"` |
| POST | `/api/v1/subscribe/check` | `get_current_active_user` + 函数内要求 superuser | 刷新订阅 TMDB 信息 | query `type?: MediaType` | `Response[null]`；非超管返回 `success=false,message="订阅不存在"` |
| GET | `/api/v1/subscribe/search` | `require_web_operation_async("subscription.search")` | 搜索所有订阅（兼容入口，deprecated） | query `type?: MediaType` | `Response[SubscriptionSearchSubmission]`；`batch_id,batch_ids:list[str],target_count,queued_count,ongoing_count,single:bool` |
| POST | `/api/v1/subscribe/search` | `require_web_operation_async("subscription.search")` | 搜索所有订阅 | query `type?: MediaType` | `Response[SubscriptionSearchSubmission]`；同上 |
| GET | `/api/v1/subscribe/search/{subscribe_id}` | `require_web_operation_async("subscription.search")` | 搜索单个订阅（兼容入口，deprecated） | path `subscribe_id: int`；query `type?: MediaType` | `Response[SubscriptionSearchSubmission]`；同上 |
| POST | `/api/v1/subscribe/search/{subscribe_id}` | `require_web_operation_async("subscription.search")` | 搜索单个订阅 | path `subscribe_id: int`；query `type?: MediaType` | `Response[SubscriptionSearchSubmission]`；同上 |

**关键行为**：`refresh` 调用 `get_scheduler().start("subscribe_refresh", source="manual", **_subscription_job_kwargs(subscription_type))`（`submaintenance.py:109`，`subscription_type` 为可选媒体类型过滤）；`reset` 以 `SubscriptionMutationService.reset(subid, actor)` 重置（`:136`）；`check` 启动 `subscribe_tmdb` 任务（`:161`）；搜索命令构造 `SearchSubscriptionsCommand` 并投递批次，返回 `SubscriptionSearchSubmission`（`:185-194,223-232`）。`SubscriptionSearchSubmission` 见 `app/schemas/subscribe.py:172-182`。

#### 1.2.4 整理（transfer）

整理域负责 durable 整理任务的人工复核/放弃、整理名称与目标路径预览、整理队列查询与清空、手动整理（预览/提交）、集数定位模板推荐与立即整理。源码：`app/api/endpoints/transfer.py:469-1730`；前缀 `/api/v1/transfer`（`app/api/routers.py:108`）。**端点数：15**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/transfer/tasks/manual-reviews` | `require_web_operation("transfer.manual_reviews")` | 分页查询人工复核/等待重试任务 | query `state?: "manual_review" 或 "retry_wait"`（alias `state`，默认 `manual_review`）、`page: int=1`、`page_size: int=30`（≤100） | `Response[TransferManualReviewPageData]`；`items: list[TransferManualReviewTaskData],total,page,page_size` |
| GET | `/api/v1/transfer/tasks/{task_id}/manual-review` | `require_web_operation("transfer.manual_review")` | 查询人工复核任务详情 | path `task_id: str` | `Response[TransferManualReviewTaskData]`；`task_id,source{storage,path},state,step{operation_id,kind,intent,evidence,error},review_revision` |
| POST | `/api/v1/transfer/tasks/{task_id}/manual-review` | `require_web_operation("transfer.manual_review.resolve")` | 人工判定外部执行结果 | path `task_id: str`；body `TransferManualReviewRequest`：`operation_id: str,decision:"not_applied" 或 "applied",reason?: str(≤2000),result_payload?: dict`（applied 时必填） | `Response[TransferManualReviewData]`；`task_id,operation_id,decision,state,review_revision`；冲突 409 |
| POST | `/api/v1/transfer/tasks/{task_id}/manual-review/discard` | `require_web_operation("transfer.manual_review.resolve")` | 放弃人工复核任务（不操作文件） | path `task_id: str`；body `TransferManualReviewDiscardRequest`：`operation_id: str,reason?: str(≤2000)` | `Response[TransferManualReviewDiscardData]`；`task_id,operation_id,discarded: bool,message`；冲突 409 |
| GET | `/api/v1/transfer/name` | `require_web_operation("transfer.name")` | 查询整理后的名称 | query `path: str`（必填）、`filetype: str`（必填；`dir` 时取目录名） | `Response[NameData]`；data：`name?: str` |
| GET | `/api/v1/transfer/name/preview` | `require_web_operation("transfer.name")` | 预览整理后名称与目标目录 | query `title: str`（必填）、`subtitle?: str`、`custom_words?: str`、`media_source?: MediaSource`、`media_id?: str`、`mtype?: MediaType`、`music_type?: str` | `Response[TransferNamePreviewData]`；`category?,target_dir?,file_name?,rename_path?,library_path?,full_path?` |
| GET | `/api/v1/transfer/queue` | `require_web_operation_async("transfer.queue")` | 查询整理队列 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[TransferJob]]`；`media?: MediaInfo 或 MusicInfo,season?: int,tasks?: list[TransferJobTask]` |
| GET | `/api/v1/transfer/queue/page` | `require_web_operation_async("transfer.queue")` | 查询受限整理队列快照 | query `page: int=1`、`count: int=100`（1..200） | `Response[TransferQueuePageData]`；`items: list[TransferQueueItemData],total,pending_total,page,count` |
| DELETE | `/api/v1/transfer/queue/all` | `require_web_operation("transfer.queue.delete")` | 批量停止并清空整理队列 | 无请求字段 | `Response[TransferQueueClearData]`；`cancelled: int,stopping: int` |
| DELETE | `/api/v1/transfer/queue` | `require_web_operation_async("transfer.queue.delete")` | 从整理队列中移除任务 | body `FileItem`（`path,storage,type,name,size` 等） | `Response[null]` |
| POST | `/api/v1/transfer/manual/target-path` | `_authorize_manual_transfer`（管理用户 + `transfer.history` 或 `transfer.file`） | 匹配手动整理目的路径 | body `ManualTransferItem`（`fileitem,fileitems,logid,logids,target_storage,target_path,media_source,media_id,music_type,season,transfer_type,episode_format,episode_detail,episode_part,episode_offset,scrape,library_type_folder,library_category_folder,preview,reorganize,from_history,skip_success` 等） | `Response[ManualTransferTargetPath]`；`target_storage?,target_path?,transfer_type?,scrape?,library_type_folder?,library_category_folder?` |
| POST | `/api/v1/transfer/manual/history` | `_authorize_manual_transfer` | 查询手动整理可复用历史 | body `ManualTransferItem` | `Response[ManualTransferHistoryInfo]`；`reorganize: bool,history_count: int` |
| POST | `/api/v1/transfer/manual` | `_authorize_manual_transfer` | 手动整理（预览/提交） | body `ManualTransferItem`；query `background?: bool=false` | 预览：`Response[ManualTransferResultData]`（`summary{total,success,failed},items:list[ManualTransferPreviewItem],message`）；提交：`Response[ManualTransferSubmissionData]`（`items:list[ManualTransferSubmissionItem],message`） |
| POST | `/api/v1/transfer/episode-format/recommend` | `require_web_operation("transfer.episode_format.recommend")` | 推荐集数定位模板 | body `EpisodeFormatRecommendItem`：`fileitem?: FileItem,fileitems?: list[FileItem]` | `Response[EpisodeFormatRecommendData]`；`rule_name,episode_format,sample_file,pattern?,rule_index?,min_file_size_mb?,sample_count?,majority_count?,confidence?,size_filter_relaxed?,native_verified_count?,native_fallback_count?,native_conflict_count?,reason?,reasons:list[str],message?` |
| GET | `/api/v1/transfer/now` | `verify_apitoken`（API_TOKEN） | 立即执行下载器文件整理 | 无请求字段 | `Response[null]` |

**核心字段说明/关键行为**

- `ManualTransferItem`（`app/schemas/transfer.py:374-483`）：`fileitem?,fileitems?: list[FileItem],logid?: int,logids?: list[int],target_storage?,target_path?,media_source?,media_id?,music_type?,musicbrainz_release_id?,music_release_regions?: list[str]（≤3，2 位 ISO）,music_release_scripts?: list[str]（≤3，4 位 ISO 15924）,music_cue_enable?,music_track_match:"strict"/"ignore_duration"/"sequential"="strict",music_target_path?,type_name?,season?,transfer_type?,episode_format?,episode_detail?,episode_part?,episode_offset?,min_filesize?: int（MiB）,scrape?,library_type_folder?,library_category_folder?,from_history?: bool=false,episode_group?,preview?: bool=false,reorganize?: bool=false,skip_success: bool=false`；音乐选项校验见 `:432-483`。
- `FileItem`（`app/schemas/file.py:67-97`，继承 `FileURI{path,storage}`）：`path,storage,type,name,basename,extension,size,modify_time,modify_time_ns,change_time_ns,children,fileid,parent_fileid,thumbnail,pickcode,drive_id,url`。
- 队列模型：`TransferJob`（`app/schemas/transfer.py:121-139`）`media?,season?,tasks?: list[TransferJobTask{fileitem?,meta?,state?,downloader?,download_hash?}]`；`TransferQueuePageData`（`:187-196`）`items,total,pending_total,page,count`，条目为 `media{media_source,media_id,title,title_year,year,poster_path,episode_run_time:list[int],origin_country:list[str]}`、`season`、`tasks[{fileitem:{path,storage,type,name,size},state}]`；`TransferQueueClearData`（`:199-206`）`cancelled,stopping`。
- 人工复核模型（`app/schemas/transfer.py:244-342`）：`TransferManualReviewTaskData{task_id,source{storage,path},state,step{operation_id,kind,intent:dict,evidence?:dict,error?:str},review_revision:int}`；`TransferManualReviewRequest{operation_id,decision:"not_applied" 或 "applied",reason?:str(≤2000),result_payload?:dict}`（`extra="forbid"`，applied 必须带 `result_payload`）；`TransferManualReviewData{task_id,operation_id,decision,state,review_revision}`；`TransferManualReviewDiscardRequest{operation_id,reason?}`；`TransferManualReviewDiscardData{task_id,operation_id,discarded,message}`。
- 预览/提交模型：`ManualTransferResultData`（`:605-612`）`summary?:{total,success,failed},items:list[ManualTransferPreviewItem],message`；`ManualTransferPreviewItem`（`:577-602`）`source,source_storage,source_item,music?,target,target_dir,success,message,failure_stage,recovery_action,overwrite_skipped,type,title,season,episode,episode_end,part,org_string,apply_words:list[str],resource_team,customization`；`ManualTransferSubmissionData`（`:633-640`）`items:list[ManualTransferSubmissionItem],message`，条目 `state:"accepted"/"completed"/"failed"/"retry_wait"/"skipped"/"manual_review",source,target,target_dir,success,message,failure_stage,recovery_action,overwrite_skipped`；`success=true` 仅表示接收或完成，入库以 `completed` 为准（`:617,626`）。
- `TransferNamePreviewData`（`:665-693`）：`category?,target_dir?,file_name?,rename_path?,library_path?,full_path?`；`EpisodeFormatRecommendData`（`:642-663`）：`rule_name,episode_format,sample_file,pattern?,rule_index?,min_file_size_mb?,sample_count?,majority_count?,confidence?,size_filter_relaxed?,native_verified_count?,native_fallback_count?,native_conflict_count?,reason?,reasons:list[str],message?`。
- 关键行为：`_authorize_manual_transfer`（`app/api/endpoints/transfer.py:1043-1051`）按是否携带 `logid/logids` 选择操作权限 `transfer.history`，否则 `transfer.file`，基础身份为 `get_current_active_manage_user`；`/manual` 的 `background` 为 query；`preview=true` 只返回预览；`logids` 多条历史按上下文分组分别执行，结果在多组时合并（`:1359-1414`）；`manual-reviews` 列表 `state` 默认 `manual_review`（`:474-477`）。

#### 1.2.5 整理历史辅助（transferhistory）

源码：`app/api/endpoints/transferhistory.py:1-84`。该模块不定义 `router`、无任何 HTTP 方法装饰器、未在 `app/api/routers.py` 登记，也没有被任何模块 `include_router`/`routes.extend`，因此**端点数：0**（无端点表）。其职责是提供手动整理历史元数据还原辅助函数：`restore_manual_transfer_history_metadata`（`:53-84`）以及 `_parse_history_season`（`:13-25`）、`_parse_history_episodes`（`:28-50`），由 `app/api/endpoints/transfer.py:19` 导入并在 `:1353`（`logids` 分组）与 `:1474`（`logid` 单条）调用，用历史记录还原 `ManualTransferItem` 的 `type_name,media_source,media_id,music_type,season,episode_group,episode_format,episode_detail,episode_offset,episode_part` 等字段。

#### 1.2.6 历史（history）

历史域提供下载历史与整理历史的查询、删除/清空、外部整理登记、下载器清理确认、损坏任务放弃、识别失败重规划，以及智能助手单条/批量重新整理。源码：`app/api/endpoints/history.py:307-715`；前缀 `/api/v1/history`（`app/api/routers.py:91`）。**端点数：12**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/history/download` | `require_operation_token("download.history.list")` | 查询下载历史（分页） | query `page: int=1`、`count: int=30`（Positive） | `Response[List[DownloadHistory]]`；响应头 `X-Total-Count` |
| DELETE | `/api/v1/history/download` | `require_web_operation("download.history.delete")` | 删除下载历史 | body `DownloadHistory`（取 `id:int`） | `Response[null]`；`success=result.success,message` |
| GET | `/api/v1/history/transfer` | `require_web_operation_async("transfer.history")` | 查询整理记录（分页/筛选） | query `title?: str`（支持 `*`/`?` 通配符）、`page: int=1`、`count: int=30`（Positive）、`status?: bool`、`origin?: "external"` | `Response[TransferHistoryPage]`；data：`list: list[TransferHistory],total:int` |
| POST | `/api/v1/history/transfer` | `get_current_active_superuser` | 登记已完成的外部整理（只写历史） | body `TransferHistoryRegisterRequest`：`src_storage: str,dest_storage: str,src: str,dest: str,mode:"copy"/"link"/"move",type:"电影"/"电视剧",title: str,year?: str,media_source: MediaSource,media_id: str,seasons?: str,episodes?: str,download_hash?: str` | `Response[TransferHistoryRegisterResult]`；data：`history: TransferHistory,created: bool`；冲突 409/校验 422 |
| DELETE | `/api/v1/history/transfer/all` | `get_current_active_superuser` | 清空旧整理记录（不删文件） | 无请求字段 | `Response[null]` |
| DELETE | `/api/v1/history/transfer` | `require_web_operation("transfer.history.delete")` | 删除整理记录（可选删源/目标） | body `TransferHistory`（取 `id:int`）；query `deletesrc?: bool=false`、`deletedest?: bool=false` | `Response[TransferHistoryDeleteResult]`；`source: TransferHistoryDeleteStep,destination: TransferHistoryDeleteStep,history:"deleted"/"retained"/"not_found",message`；步骤 `status:"not_requested"/"deleted"/"already_missing"/"failed",message` |
| POST | `/api/v1/history/transfer/{history_id}/cleanup-resolved` | `require_web_operation("transfer.history.delete")` | 确认下载器清理已完成 | path `history_id: int` | `Response[null]` |
| POST | `/api/v1/history/transfer/{history_id}/discard-corrupt` | `require_web_operation("transfer.history.delete")` | 放弃损坏的整理任务（保留历史） | path `history_id: int` | `Response[TransferHistoryDiscardResult]`；data：`history_id: int` |
| POST | `/api/v1/history/transfer/{history_id}/replan` | `require_web_operation("transfer.history.replan")` | 修正识别失败的整理计划 | path `history_id: int`；body `TransferHistoryReplanRequest`：`task_id: str,settlement_revision: int,media_source: MediaSource,media_id: str,media_type:"movie"/"tv",season?: int,episode?: int` | `Response[null]`；排队不代表整理成功（受理状态 `success/message`） |
| POST | `/api/v1/history/transfer/{history_id}/ai-redo` | `require_web_operation_async("transfer.history.redo")` + `require_agent_access_async` | 智能助手重新整理单条历史 | path `history_id: int` | `Response[ProgressKeyData]`；data：`progress_key: str`；未启用 AI/记录不存在返回 `success=false` |
| POST | `/api/v1/history/transfer/ai-redo` | `require_web_operation_async("transfer.history.redo_batch")` + `require_agent_access_async` | 智能助手批量重新整理 | body `BatchTransferHistoryRedoRequest`：`history_ids: list[int]` | `Response[BatchProgressKeyData]`；`progress_key: str,history_ids: list[int]` |
| GET | `/api/v1/history/empty/transfer` | `get_current_active_superuser` | 清空整理记录（兼容入口，deprecated，隐藏于 OpenAPI） | 无请求字段 | `Response[null]` |

**核心字段说明/关键行为**

- `DownloadHistory`（`app/schemas/history.py:94-127`）：`id,path,type,title,year,media_source,media_id,music_type,seasons,episodes,image,poster,download_hash,torrent_name,torrent_description,torrent_site,userid,username,channel,date,note:JsonData,media_category_id,media_category,classification_rule_id,classification_policy_revision,classification_source,episode_group`。非超管/渠道令牌的下载历史按权限过滤：`_resolve_download_history_filters`（`app/api/endpoints/history.py:268-304`）；管理员或 `manage.downloading` 看全部，`search.resource`/`subscribe` 相关用户只看本人。
- `TransferHistory`（`app/schemas/history.py:129-202`）：`id,origin,registration,transfer_task_id,transfer_settlement_revision,src_storage,dest_storage,src_fileitem:JsonData,dest_fileitem:JsonData,src,dest,mode,type,media_category_id,category,classification_rule_id,classification_policy_revision,classification_source,title,year,media_source,media_id,music_type,total_tracks,audio_format,audio_lossless,bit_depth,sample_rate,bitrate,seasons,episodes,image,download_hash,episode_group,episode_format,episode_detail,episode_offset,episode_part,status:bool,errmsg,failure_stage,recovery_action,retry_count,retry_exhausted,auto_paused,cleanup_status,cleanup_error,date,files:JsonData`；`transfer_task_id/transfer_settlement_revision` 仅内部使用、不出现在公开投影（`:136-143`）。`TransferRegistrationAudit`（`:20-37`）`actor_id,actor_name,registered_at,verification:"matching_sizes"/"native_hardlink"/"destination_only",source_state:"present"/"absent"`。
- `TransferHistoryRegisterRequest`（`:39-92`）：`src_storage,dest_storage,src,dest,mode:"copy"/"link"/"move",type:"电影"/"电视剧",title,year?,media_source,media_id,seasons?,episodes?,download_hash?`；`TransferHistoryRegisterResult{history,created}`；`TransferHistoryReplanRequest{task_id,settlement_revision,media_source,media_id,media_type:"movie"/"tv",season?,episode?}`（`:229-246`）；`BatchTransferHistoryRedoRequest{history_ids:list[int]}`（`:213-219`）；`TransferHistoryDiscardResult{history_id}`（`:221-227`）。
- 关键行为：`DELETE /history/transfer` 的 `source/destination` 步骤结果在 `TransferHistoryDeleteResult` 中独立表达，`history` 字段表示记录本身是否删除；`replan` 对冲突/校验失败以 `success=false` 返回而非抛 409；`ai-redo` 需要 `ai_agent_enable` 配置开启，返回的 `progress_key` 供进度查询。

#### 1.2.7 存储（storage）

存储域提供整理目录配置查询、存储实例/类型目录、网盘统一管理入口、文件浏览（普通/Agent）、建目录/删除/下载/图片预览/重命名。源码：`app/api/endpoints/storage.py:60-731`；前缀 `/api/v1/storage`（`app/api/routers.py:107`）。**端点数：12**。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/storage/directories` | `require_web_operation("storage.settings")` | 查询目录配置（按用途/存储类型/名称筛选） | query `directory_type: str="all"`（download/library/all）、`storage_type: str="all"`（local/remote/all）、`name?: str`、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[list[TransferDirectoryConf]]`；字段见下 |
| GET | `/api/v1/storage/options` | `get_current_active_user` | 查询可用存储选项 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[StorageOption]]`；`id?,name,type` |
| POST | `/api/v1/storage/instances` | `get_current_active_superuser` | 保存存储实例名称与顺序 | body `List[StorageInstanceSettings]`：`id: str(≤48),type: str,name: str`（`extra="forbid"`） | `Response[List[StorageOption]]`；data 为保存后的存储选项 |
| GET | `/api/v1/storage/catalog` | `get_current_active_user` | 查询存储类型目录 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[StorageCatalogOption]]`；`type,name,name_i18n,icon,remote:bool` |
| POST | `/api/v1/storage/manage` | `get_current_active_superuser` | 网盘存储统一管理入口 | body `ManageRequest`：`target: str,action: str,params: dict`（原样透传） | `Response[dict]`；`success/message/data` 来自 `StorageChain().manage_storage` 结果 |
| POST | `/api/v1/storage/list` | `require_web_operation("storage.list")` | 查询所有目录和文件 | body `FileItem`；query `sort?: str="updated_at"`（name/updated_at）、`keyword?: str`（支持 `*`/`?`）、`case_sensitive: bool=false`、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[FileItem]]` |
| POST | `/api/v1/storage/agent/list` | `require_web_operation("storage.list")` | 查询 Agent 可用目录和文件（仅已配置下载/媒体库根） | body `FileItem`；query `sort?: str="updated_at"`、`keyword?: str`、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[FileItem]]` |
| POST | `/api/v1/storage/mkdir` | `require_web_operation("storage.mkdir")` | 创建目录 | body `FileItem`；query `name: str`（必填） | `Response[null]` |
| POST | `/api/v1/storage/delete` | `require_web_operation("storage.delete")` | 删除文件或目录 | body `FileItem` | `Response[null]` |
| POST | `/api/v1/storage/download` | `require_web_operation("storage.list")` | 下载文件 | body `FileItem` | 原生 `FileResponse`（`application/octet-stream`；失败返回 `Response[null]`，`success=false`） |
| POST | `/api/v1/storage/image` | `require_web_operation("storage.list")` | 预览图片 | body `FileItem` | 原生 `Response`（`image/jpeg` 二进制；读取失败 500） |
| POST | `/api/v1/storage/rename` | `require_web_operation("storage.rename")` | 重命名文件或目录 | body `FileItem`；query `new_name: str`（必填）、`recursive?: bool=false` | `Response[null]` |

**核心字段说明/关键行为**

- `FileItem`（`app/schemas/file.py:67-97`）：`path,storage,type,name,basename,extension,size,modify_time,modify_time_ns,change_time_ns,children,fileid,parent_fileid,thumbnail,pickcode,drive_id,url`；`storage` 默认 `"local"`。
- `TransferDirectoryConf`（`app/schemas/system.py:454-478`）：`name,priority,storage,download_path,library_path,library_storage,media_type,media_category,media_category_id,download_type_folder,download_category_folder,monitor_type,monitor_mode,transfer_type,overwrite_mode,renaming,scraping,notify,library_type_folder,library_category_folder`。
- `StorageOption{id?,name,type}`、`StorageInstanceSettings{id,type,name}`（`extra="forbid"`）、`StorageCatalogOption{type,name,name_i18n,icon,remote}`（`app/schemas/storage.py:38-69`）；`ManageRequest{target,action,params:dict}`（`app/schemas/common.py:96-106`）。
- 关键行为：非超级管理员的文件管理范围被限制在已配置下载/媒体库目录，并要求服务端按路径验证对象身份（`storage.py:471-502`）；`/agent/list` 只允许浏览已验证的已配置根，不提供创建/改名/删除入口（`:505-525`）；`/rename` 的 `recursive=true` 会对目录内媒体/字幕/歌词/音频文件逐个识别并按整理模板重命名（`:656-731`）；`/mkdir` 与 `/rename` 拒绝含路径分隔符的名称；`/download` 对远端存储下载到临时目录并在响应后清理临时副本（`:588-631`）。

#### 1.2.8 媒体服务器（mediaserver）

媒体服务器域覆盖媒体服务器搜索、流清单/流代理/字幕/歌词/章节图、剧集与季/集/详情/浏览/索引/筛选、存在性与缺失查询、播放/已看/删除、收藏、最新/正在播放、壁纸、账号绑定，以及本地媒体库配置管理。源码：`app/api/endpoints/mediaserver.py:568-2801`；前缀 `/api/v1/mediaserver`（`app/api/routers.py:109`）。**端点数：38**（37 个装饰器：36 个单方法 + `/stream` 一个 `api_route` 声明 GET/HEAD，按“方法+路径”计 2 条）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/mediaserver/stream-ticket` | `require_web_operation("storage.list")` | 为文件管理器选中的媒体文件签发流式播放票据 | body `MediaServerFileStreamTicketRequest`：`file: FileItem,media_type:"video"/"audio"="video"` | `Response[MediaServerFileStreamTicket]`；`item_id,title,media_type` |
| GET | `/api/v1/mediaserver/search` | `verify_token` | 搜索已配置媒体服务器中的电影/电视剧/音乐单曲 | query `keyword: str`（1..120，必填）、`type?: list[str]`（alias `type`）、`limit: int=30`（1..50）、`server?: str`、`library_id?: str` | `Response[List[MediaServerPlayItem]]`；字段见下 |
| GET | `/api/v1/mediaserver/stream-info` | `verify_token` | 查询媒体流、播放路由与外挂字幕 | query `itemid: str`（必填）、`server?: str`、`media_source_id?: str` | `Response[MediaServerStreamInfo]`；`item_id,server,server_type,title,content_url,strm_url,playback_routes,media_type,artist,album,subtitles,chapters,lyrics_url,media_source_id,play_session_id,progress_sync_mode,resume_position_ms,duration_ms,danmaku_enabled,series_name,season_number,episode_number,year,tmdb_id,file_name,file_size` |
| POST | `/api/v1/mediaserver/stream-info/music` | `verify_token` | 匹配已入库音乐曲目并返回流与歌词 | body `MediaServerMusicStreamRequest`：`media_source,media_id,title,artists: list[str],artist?,album?,album_artist?,year?,track_number?,disc_number?` | `Response[MediaServerStreamInfo]`；音乐功能关闭时 403 |
| GET | `/api/v1/mediaserver/stream` | `verify_media_stream_token` | 流式读取已入库媒体（GET 分块传输） | query `itemid: str`（必填）、`server?: str`、`media_source_id?: str`、`play_session_id?: str`；可选 `Range` 头 | 原生 `StreamingResponse`；206 部分内容/416 范围无效（`Response[None]`）；非统一包装 |
| HEAD | `/api/v1/mediaserver/stream` | `verify_media_stream_token` | 流式读取已入库媒体（HEAD 元数据/Range 探测） | 同 GET（query 同上） | 原生 `StreamingResponse`（无响应体）；非统一包装 |
| GET | `/api/v1/mediaserver/chapter-image` | `verify_resource_token` | 代理读取章节缩略图 | query `itemid: str`（必填）、`index: int`（必填；本地库负数表示作品图/分库封面）、`server?: str` | 原生 `StreamingResponse`（图片流）；404 `Response[null]` |
| GET | `/api/v1/mediaserver/stream-subtitle` | `verify_token` | 流式读取同名外挂字幕 | query `itemid: str`（必填）、`subtitle_id: str`（必填；文件名或 `ms:` 服务端标识）、`server?: str` | 原生 `StreamingResponse`；206/416 |
| GET | `/api/v1/mediaserver/stream-lyrics` | `verify_token` | 流式读取音乐同名 LRC 歌词 | query `itemid: str`（必填）、`server?: str`、`media_source_id?: str` | 原生 `StreamingResponse`（UTF-8 文本）；404 |
| GET | `/api/v1/mediaserver/episodes` | `verify_token` | 查询电视剧全部可播放单集 | query `itemid: str`（必填）、`server?: str` | `Response[dict[int, dict[int, str]]]`（季→集→条目标识） |
| GET | `/api/v1/mediaserver/episode-metadata` | `verify_token` | 查询已入库电视剧单季集展示信息 | query `itemid: str`（必填）、`season: int`（≥0，必填；0=特别篇）、`server?: str`、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[list[TmdbEpisode]]`；`air_date,episode_number,episode_type,id,name,overview,runtime,season_number,still_path,vote_average,crew,guest_stars` |
| GET | `/api/v1/mediaserver/episodes/{itemid}/{season}` | `verify_token` | 查询电视剧单季单集条目标识 | path `itemid: str`、`season: int`；query `server?: str` | `Response[dict[int, str]]`（集号→条目标识） |
| GET | `/api/v1/mediaserver/play/{itemid:path}` | `verify_token` | 在线播放（解析播放地址） | path `itemid: str`（path 转换器）；query `server?: str` | `Response[MediaServerPlayData]`；`url,item_id,server_id,server_type` |
| GET | `/api/v1/mediaserver/exists` | `require_operation_token("library.exists")` | 查询本地是否存在（数据库） | query `title?: str`、`year?: str`、`mtype?: str`、`media_source?: MediaSource`、`media_id?: str`、`season?: int`（`media_source/media_id` 必须同时提供） | `Response[MediaServerExistsData]`；data：`item: dict[str,str]`（命中含 `id`，可选 `server`；未命中 `{}`） |
| POST | `/api/v1/mediaserver/exists_remote` | `verify_token` | 查询媒体服务器已存在的剧集信息 | body `MediaInfo`（`media_source,media_id,type,title,year,season,episode_group` 等） | `Response[MediaServerExistingEpisodes]`；data 为 `dict[int, list[int]]`（季号→已存在集号；未命中 `{}`；指定 `season` 时仅返回该季） |
| POST | `/api/v1/mediaserver/notexists` | `verify_token` | 查询媒体库缺失信息 | body `MediaInfo`；query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[NotExistMediaInfo]]`；每项 `season?,episodes:list[int],total_episode?,start_episode?,require_complete_coverage?:bool` |
| POST | `/api/v1/mediaserver/played` | `verify_token` | 修改当前账号已播放状态 | body `MediaServerPlayedRequest`：`server: str,item_id: str,played: bool` | `Response[bool]`；data 为目标状态 |
| POST | `/api/v1/mediaserver/delete` | `verify_token` | 删除媒体服务器条目 | body `MediaServerDeleteRequest`：`server: str,item_id: str` | `Response[bool]`；确认删除为 true |
| GET | `/api/v1/mediaserver/favorites` | `verify_token` | 当前用户收藏的媒体库条目 | query `server?: str`、`count: int=20`（1..100）、`page: int=1`（≥1） | `Response[List[MediaServerPlayItem]]` |
| GET | `/api/v1/mediaserver/favorites/status` | `verify_token` | 查询单个条目是否已收藏 | query `server: str`（1..120，必填）、`item_id: str`（1..200，必填） | `Response[bool]` |
| POST | `/api/v1/mediaserver/favorite` | `verify_token` | 收藏或取消收藏媒体库条目 | body `MediaServerFavoriteRequest`：`server,item_id,favorite: bool,server_type?,item_type?,media_type?,title?,year?,link?,use_cookies?` | `Response[bool]` |
| GET | `/api/v1/mediaserver/latest` | `require_operation_token("library.latest")` | 最新入库条目 | query `server: str`（必填）、`count?: int=20`、`page?: int`（传入 page 时按 count 分页） | `Response[List[MediaServerPlayItem]]` |
| GET | `/api/v1/mediaserver/playing` | `verify_token` | 正在播放条目 | query `server: str`（必填）、`count?: int=12` | `Response[List[MediaServerPlayItem]]` |
| GET | `/api/v1/mediaserver/library` | `verify_token` | 媒体库列表 | query `server: str`（必填）、`hidden?: bool=false`、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[MediaServerLibrary]]`；`server,id,item_id,server_id,server_type,name,path,type,item_count,index_state,image,image_list,link,use_cookies` |
| GET | `/api/v1/mediaserver/wallpapers` | `verify_token` | 当前用户可见的媒体库壁纸 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[list[str]]`；响应头 `Cache-Control: private, no-store` |
| GET | `/api/v1/mediaserver/browse` | `verify_token` | 分页浏览媒体库内容 | query `server: str`（必填）、`library_id?`、`parent_id?`、`item_type?`、`genre?`、`year?: int`、`played_filter?: "played"/"unplayed"`、`sort_by?: "date_created"/"premiere_date"/"rating"/"name"/"random"`、`sort_order?: "asc"/"desc"`、`keyword?`、`start_index: int=0`（≥0）、`limit: int=30`（1..100） | `Response[MediaServerBrowsePage]`；`items: list[MediaServerBrowseItem],total_count,start_index,limit,has_more,next_start_index` |
| GET | `/api/v1/mediaserver/browse/index` | `verify_token` | 查询按名称排序的媒体库首字母索引 | query 模型 `MediaServerBrowseIndexQuery`：`server`（必填）、`library_id?`、`item_type?`、`genre?`、`year?`、`played_filter?`、`keyword?`、`sort_order:"asc"/"desc"="asc"`、`refresh: bool=false` | `Response[MediaServerBrowseIndex]`；`entries: list[{letter,offset,item_id}]`；响应头 `Cache-Control: private, no-store` |
| GET | `/api/v1/mediaserver/filters` | `verify_token` | 查询媒体库可用筛选与排序选项 | query `server: str`（必填）、`library_id?: str` | `Response[MediaServerFilterOptions]`；`genres:list[str],years:list[int],item_types:list[str],sort_options:list[str]` |
| GET | `/api/v1/mediaserver/detail` | `verify_token` | 查询单个条目完整详情 | query `itemid: str`（必填）、`server?: str` | `Response[MediaServerItemDetail]`；BrowseItem 全字段 + `artist,album,disc_number,track_number,tagline,official_rating,genres,studios,people,media_source,media_id,imdb_id,tmdb_id,tvdb_id,douban_id,parent_id,season_name,season_count,episode_count,media_sources,part_count,parts,chapters,ratings,play_url,can_play` |
| GET | `/api/v1/mediaserver/seasons` | `verify_token` | 查询电视剧全部季卡片信息 | query `itemid: str`（必填）、`server: str`（必填）、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[MediaServerBrowseItem]]` |
| GET | `/api/v1/mediaserver/season-episodes` | `verify_token` | 查询指定季全部单集详情卡片 | query `itemid: str`（必填）、`server: str`（必填）、`season_id?: str`（优先于 season）、`season?: int`（≥0）、`page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[MediaServerBrowseItem]]` |
| POST | `/api/v1/mediaserver/progress` | `verify_token` | 回传原生播放器播放进度 | body `MediaServerProgressReportRequest`：`item_id,server,media_source_id?,position_ms:int=0,duration_ms?,is_paused:bool=false,state:"started"/"playing"/"paused"/"stopped"="playing",event_name?,play_session_id?,client_id?,device_name?,platform?,app_version?,play_method:"DirectPlay"/"DirectStream"/"Transcode"="DirectPlay",playback_time_ms?,audio_stream_index?,subtitle_stream_index?,seq?` | `Response[MediaServerProgressReportResult]`；`reported: bool,mode:"session"/"userdata"/"scrobble"/"unsupported",play_session_id?,needs_account_bind: bool,detail?` |
| GET | `/api/v1/mediaserver/account-bindings` | `verify_token` | 查询当前用户媒体服务器账号绑定状态 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[MediaServerAccountBinding]]`；`server,server_type,sync_mode,supports_binding,bound,status,remote_username,source,updated_at` |
| POST | `/api/v1/mediaserver/account-bindings` | `verify_token` | 绑定当前用户媒体服务器账号 | body `MediaServerAccountBindRequest`：`server: str,username?: str,password?: str,token?: str` | `Response[MediaServerAccountBinding]`；`server,server_type,sync_mode,supports_binding,bound,status,remote_username,source,updated_at` |
| DELETE | `/api/v1/mediaserver/account-bindings/{server}` | `verify_token` | 解绑当前用户媒体服务器账号 | path `server: str` | `Response[null]`；未绑定也返回 success=true 并附说明 |
| GET | `/api/v1/mediaserver/local-libraries` | `_local_members`（本地网页超级管理员） | 读取本地媒体库配置 | 无请求字段 | `Response[LibrarySettings]`；`revision,enabled,folders:list[LocalFolder],members:dict[int,str],storages,storage_types,scan{state,library_id,progress,updated_at,changed,removed,message}` |
| POST | `/api/v1/mediaserver/local-libraries` | `_local_members` | 编辑本地媒体库或刷新索引 | body `LibraryChange`：`revision,action:"save"/"remove"/"refresh"/"stop"/"set_enabled",enabled?,id?,name?,root?,cover_data?,storage?,merge_group?,convert?,users?,allowed_ratings?` | `Response[LibrarySettings]`；响应头 `Cache-Control: private, no-store` |
| GET | `/api/v1/mediaserver/clients` | `verify_token` | 查询可用媒体服务器 | query `page?: int`、`count?: int`（Compatible，自动切片） | `Response[List[ServiceClientInfo]]`；每项 `name,type` |

**核心字段说明/关键行为**

- `MediaServerPlayItem`（`app/schemas/mediaserver.py:904-931`）：`id?,item_id?,server?,server_id?,title?,subtitle?,year?,type?,item_type?,played?,unplayed_count?,image?,link?,percent?,BackdropImageTags:list[str],server_type?,use_cookies?,favorite?`。
- `MediaServerStreamInfo`（`:406-445`）：`item_id,server?,server_type?,title,content_url,strm_url?,playback_routes:list[MediaServerPlaybackRoute],media_type:"video"/"audio",artist?,album?,subtitles:list[MediaServerSubtitleTrack],chapters:list[MediaServerChapter],lyrics_url?,media_source_id?,play_session_id?,progress_sync_mode?,resume_position_ms?,duration_ms?,danmaku_enabled:bool,series_name?,season_number?,episode_number?,year?,tmdb_id?,file_name?,file_size?`；`MediaServerPlaybackRoute`（`:325-346`）`kind,url,probe_url?,headers:dict,priority:int,requires_same_origin_auth:bool`；`MediaServerSubtitleTrack`（`:298-307`）`subtitle_id,title,language?,url`；`MediaServerChapter`（`:349-403`）`start_ms,title,image_url?,preview_only?`（`image_index` 仅服务端构造，`exclude=True`）。
- `MediaServerBrowseItem`（`:536-572`）：`item_id,server?,server_type?,item_type,media_type?,title,original_title?,subtitle?,overview?,year?,premiere_date?,rating?,critic_rating?,duration_ms?,poster?,backdrop?,thumb?,series_id?,series_name?,season_id?,season_number?,episode_number?,child_count?,played?,unplayed_count?,played_percentage?,resume_position_ms?,use_cookies?,favorite?`；`MediaServerBrowsePage`（`:574-585`）`items,total_count,start_index,limit,has_more,next_start_index`；`MediaServerBrowseIndex{entries:list[{letter,offset,item_id}]}`（`:629-637`）；`MediaServerFilterOptions{genres,years,item_types,sort_options}`（`:639-648`）。
- `MediaServerItemDetail`（`:650-684`）在 BrowseItem 上追加 `artist,album,disc_number,track_number,tagline,official_rating,genres:list[str],studios:list[str],people:list[MediaServerPerson],media_source?,media_id?,imdb_id?,tmdb_id?,tvdb_id?,douban_id?,parent_id?,season_name?,season_count?,episode_count?,media_sources:list[MediaServerMediaSource],part_count?,parts:list[MediaServerPartItem],chapters,ratings,play_url?,can_play:bool`。
- `MediaServerPlayData{url,item_id?,server_id?,server_type?}`（`:117-126`）；`MediaServerExistsData{item:dict[str,str]}`（`:128-137`）；`MediaServerExistingEpisodes = dict[int, list[int]]`（`:139-143`）；`NotExistMediaInfo{season?,episodes?,total_episode?,start_episode?,require_complete_coverage?}`（`:145-154`）；`MediaServerPlayedRequest{server,item_id,played}`（`:186-196`）；`MediaServerDeleteRequest{server,item_id}`（`:198-212`）；`MediaServerFavoriteRequest{server,item_id,favorite,server_type?,item_type?,media_type?,title?,year?,link?,use_cookies?}`（`:214-231`）；`MediaServerLibrary{server,id,item_id,server_id,server_type,name,path,type,item_count,index_state,image,image_list,link,use_cookies}`（`:233-251`）。
- `MediaServerProgressReportRequest`（`:686-725`）与 `MediaServerProgressReportResult`（`:727-743`）：`reported,mode,play_session_id,needs_account_bind,detail`；`MediaServerAccountBinding`（`:745-766`）：`server,server_type,sync_mode,supports_binding,bound,status,remote_username,source,updated_at`；`MediaServerAccountBindRequest`（`:768-777`）：`server,username?,password?,token?`；`MediaServerFileStreamTicketRequest{file: FileItem,media_type:"video"/"audio"="video"}`（`:796-805`）；`MediaServerFileStreamTicket{item_id,title,media_type}`（`:807-817`）。
- 本地库模型（`app/adapters/system/locallibrary.py`）：`LibraryChange`（`:128-149`）`revision,action:"save"/"remove"/"refresh"/"stop"/"set_enabled",enabled?,id?,name?,root?,cover_data?,storage?,merge_group?,convert?,users?,allowed_ratings?`；`LibrarySettings`（`:151-170`）`revision,enabled,folders:list[LocalFolder],members:dict[int,str],storages:dict[str,str],storage_types:dict[str,str],scan`；`LocalFolder`（`:72-121`）`id,name,root,storage,storage_type,users,merge_group,convert,allowed_ratings,cover_id,cover_url`（`cover_url` 为 computed field）。
- 鉴权/作用域：除 `/exists`（`library.exists`）、`/latest`（`library.latest`）、`/stream-ticket`（`storage.list`）以及 `/local-libraries`（`_local_members`，本地网页超级管理员）外，媒体服务器端点均只做 `verify_token`/资源令牌/流令牌身份校验；可见库与条目权限由 `_media_access`/`media_library_scope` 按成员与已绑定账号收窄。`/local-libraries` 的 `_local_members`（`app/api/endpoints/mediaserver.py:2747-2756`）要求本地网页超级管理员且禁止渠道代理令牌；`/stream-info/music` 在音乐功能关闭时 403；`/exists_remote`、`/notexists` 在媒体库查询未完成时 503；`/browse/index` 在媒体服务器未提供索引时 404；`/played` 与 `/favorite` 等写操作在未绑定账号/权限不足时返回 HTTP 错误，而不是 `success=false`。

#### 1.2.9 P1 端点计数汇总与统计口径

| 域/模块 | 源码文件 | 端点数（方法+路径） | 装饰器数 | 说明 |
|---|---|---|---|---|
| 订阅 subscribe | `app/api/endpoints/subscribe.py` | 26 | 26 | 独立 router，前缀 `/subscribe` |
| 订阅执行 subexecution | `app/api/endpoints/subexecution.py` | 7 | 7 | 独立 router，同挂 `/subscribe` |
| 订阅维护 submaintenance | `app/api/endpoints/submaintenance.py` | 10 | 10 | 5 路径 × GET+POST；经 `subscribe.py:121` 并入 `/subscribe` |
| 整理 transfer | `app/api/endpoints/transfer.py` | 15 | 15 | 前缀 `/transfer` |
| 整理历史辅助 transferhistory | `app/api/endpoints/transferhistory.py` | 0 | 0 | 仅辅助函数，无 router |
| 历史 history | `app/api/endpoints/history.py` | 12 | 12 | 前缀 `/history` |
| 存储 storage | `app/api/endpoints/storage.py` | 12 | 12 | 前缀 `/storage` |
| 媒体服务器 mediaserver | `app/api/endpoints/mediaserver.py` | 38 | 37 | `/stream` 单装饰器声明 GET/HEAD，按 2 条方法路由计 |
| **合计** | — | **120** | **119** | 全部前缀以 `/api/v1` 为根 |

**计数方法**：对上述 8 个文件做 AST 静态扫描，统计函数装饰器中 `get/post/put/delete/patch/api_route`（及检查 `add_api_route`、`include_router`、`routes.extend`）；同时核对 `app/api/routers.py:73-122`、`app/api/apiv1.py:9-15`、`app/startup/initializers/routers.py:70-89` 的挂载前缀。计数单位为“HTTP 方法 + 完整路径”路由条目：一个 `api_route(methods=["GET","HEAD"])` 计 2 条（`app/api/endpoints/mediaserver.py:1525-1536`）；`submaintenance` 每条路径的 GET/POST 两个堆叠装饰器各计 1 条（共 10 条）；`transferhistory` 无任何方法装饰器计 0 条；未发现 `add_api_route`、`routes.append`、其他 `include_router` 或 WebSocket 路由；除 `subscribe.py:121` 外，这 8 个模块之间无其他路由并入。因此表格路由行数与静态扫描结果一致：26+7+10+15+0+12+12+38 = 120。

**不确定点/源码未明确**

- `GET /api/v1/mediaserver/clients` 的端点 docstring 写“此接口不据此分页”，但按 `ResponseAPIRoute` 的实际规则（`app/api/response.py:175-227,382-468`），该路由 `response_model=List[ServiceClientInfo]` 且 `page/count` 默认均为 `None`，显式传参会由路由器对 `data` 自动切片；本部分按实际代码行为记录，此差异属源码注释与实现不一致（源码未明确以哪一方为准，建议最终契约按自动切片描述或修正注释）。
- `submaintenance` 的 GET 兼容路由在源码中标记 `include_in_schema=False, deprecated=True`，其行为与同路径 POST 相同（共享同一函数），但文档未声明保留期限（源码未明确）。
- `history/transfer/ai-redo` 与单条 `ai-redo` 的进度键生成/后台任务注册细节由 `_start_ai_redo_task`/`_submit_batch_ai_redo` 内部实现（定义见 `app/api/endpoints/history.py:113`、`:239`，端点调用见 `:610-703`），本部分只记录端点可见字段。

### 1.3 v3 新增域

> **本部分范围与口径**：**1.3+1.4 合计 26 模块 / 222 端点**。覆盖 MoviePilot v3（上游只读快照 `历史只读快照（未随仓库分发）`，git HEAD `eba3840`）中除 1.1 / 1.2 节负责域之外的 26 个端点模块。
>
> **挂载事实**：`app/api/apiv1.py:9-15` 按 `API_V1_ROUTER_SPECS`（`app/api/routers.py:75-122`）把各 `router` 挂到 `API_V1_STR=/api/v1`（`app/runtime/config.py:323`）。未直接登记在 `routers.py` 的模块经 `routes.extend` 并入：
> - `pluginfolder.router` → `plugin.router`（`app/api/endpoints/plugin.py:101`），真实前缀 `/api/v1/plugin`；
> - `module.router` → `system.router`（`app/api/endpoints/system.py:106`），真实前缀 `/api/v1/system`；该模块归 1.1.9 小节，本部分不重复列出；
> - `identifier.router` → `system.router`（`system.py:105`），归 1.1 节的 P0 核心域，本部分不列。
>
> 其余特殊挂载：`agent` 在 `/message/agent`（`routers.py:87`）；`mcpkey.audit_router` 在 `/mcp`（`routers.py:118`）；`github.initialization_router` 在 `/login/github-auth`（`routers.py:97`）；`annualreport` 前缀为 `/annual-report`（`routers.py:96`）；`pluginclone` / `plugininstance` / `pluginloglevel` / `plugintarget` 均挂 `/plugin`（`routers.py:104-108`）。
>
> **统一响应**：`Response[T] = {success: bool, message: str = "", data: T | null}`（`app/schemas/response.py:15-38`），无 `code` 字段。本部分除 `openai`/`anthropic` 外均使用 `ResponseAPIRouter`（默认 `route_class=ResponseAPIRoute`，`app/api/response.py:158-300,530-542`）：凡 `response_model` 非 `Response` 子类、且不满足 `response_model=None` / 204·304 / 非 `JSONResponse` 响应类 / `openapi_extra` 强制 raw 的端点，路由都会把返回结果自动包装为 `Response[T]={success:true, message:"", data:T}`（即使端点函数直接返回模型、列表或字典）；端点已返回 `Response[T]` 的不二次包装。因此表中绝大多数行为 `Response[X]`，字段位于 `data` 内。真正不经统一壳的仅限：plain `APIRouter` 的 openai/anthropic 协议响应（`openai.py:65`、`anthropic.py:54`）、SSE/流式/文件/HTML/纯文本/204 等原生响应、`response_model=None` 直接返回原生 Response 的端点，以及显式 `openapi_extra={RAW_RESPONSE_OPENAPI_KEY: True}` 强制 raw 的端点（逐条在表中注明）。可选分页 `CompatiblePageParam` / `CompatibleCountParam`：`page`/`count` 同时省略返回完整结果，任一出现即分页，默认每页 50、上限 200，总数写入响应头 `X-Total-Count`（`app/api/response.py:83-107,144`）。
>
> **鉴权列记号**（均为 FastAPI `Depends` / `Security` 依赖名）：
> - `verify_token`：JWT / `X-API-KEY` / `?apikey=` / `?token=` 任一有效凭据（`app/adapters/web/security/access.py:308`）；`verify_apitoken`：仅实例 `API_TOKEN`（`X-API-KEY` 头或 `?token=` 兼容查询参数）。
> - `superuser` = `get_current_active_superuser`；`superuser_async` = `get_current_active_superuser_async`（`app/api/dependencies/auth.py:469`，非超管 403）。
> - `op("x")` = `require_operation_token("x")`：先 `verify_token` 再实时校验操作权限/渠道令牌 `agent_operation` 匹配（`auth.py:306`）；`webop("x")` = `require_web_operation(_async)("x")`（`auth.py:280`）。
> - `agent_access` = `require_agent_access`：超管或具备 `agent_chat` 能力（`auth.py:168`）；`agent_resource_access` = `require_agent_resource_access`（仅资源令牌，用于 Agent 附件下载）。
> - `mcp_access` = `verify_mcp_access`（`app/api/dependencies/mcpkey.py:310`）：按 `X-API-KEY` > `Authorization: Bearer` > `?apikey=` 优先级认证，个人 `mpm_` 密钥仅可走请求头；只接受全局 `API_TOKEN` 与个人 MCP 密钥，网页 JWT 不可；先校验 `Origin`。
> - `local_web_user` / `local_web_superuser` / `local_web_superuser_audit`：mcpkey 私有依赖，仅真实本地网页登录会话（个人 MCP 密钥、全局 `API_TOKEN`、渠道令牌均拒绝）。
> - `widget_grant` = `get_widget_grant`：仅 `Authorization: Bearer` 的小组件专用凭据（`app/api/dependencies/widget.py:55`）。
> - OpenAI / Anthropic / MCP 的协议专用鉴权在 1.3.2 详述。

#### 1.3.1 音乐库 music（11 个端点）

提供音乐身份识别、MusicBrainz 识别缓存管理、榜单/新发行/豆瓣标签探索、专辑与艺术家详情及关联浏览、专辑批量入库状态查询。源码：`app/api/endpoints/music.py:46-430`；模型 `app/schemas/music.py:15-391`；操作权限登记 `app/agent/policy/api.py:704-714`。router 级依赖 `require_music_enabled`（`music.py:36-46`，音乐功能关闭时本模块全部 403）。本模块**不含**独立歌词/搜索端点：歌词文本作为 `MusicInfo.lyrics` 字段随元数据返回，独立歌词流在 `app/api/endpoints/mediaserver.py:930`（1.2 节 P1 域），音乐搜索在 `app/api/endpoints/media.py:493`（1.1 节 P0 核心域）。本模块使用 `ResponseAPIRouter`：`/cache*` 已显式返回 `Response[T]`，其余端点由路由把返回的模型/列表包装为 `Response[...]`（字段见下表，位于 `data` 内）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/music/recognize` | `op("music.recognize")` | 按来源+原生 ID 识别音乐元数据详情（未识别 404） | Body `MusicRecognizeRequest`：`media_source: MediaSource`、`media_id: str`、`music_type?: "recording"\|"album"` | `Response[MusicInfo]`：data 内 `type="音乐"`、`music_type`、`media_source`、`media_id`、`title`、`artists[]`、`album`、`lyrics?`、`audio_quality` 等 |
| GET | `/api/v1/music/cache` | `superuser_async` | 查询 MusicBrainz 识别缓存统计与明细 | 无 | `Response[MusicRecognitionCacheData]`：`count`、`recognized`、`unrecognized`、`data[]`（`MusicRecognitionCacheItem`：`key`、`media_id`、`title`、`artists[]`、`album`、`year`、`music_type`、`cover_url`） |
| DELETE | `/api/v1/music/cache/{cache_key:path}` | `superuser_async` | 按缓存键删除单条识别缓存（键可含 `/`；不存在返回 `success=false`） | Path `cache_key: str` | `Response[null]` |
| DELETE | `/api/v1/music/cache` | `superuser_async` | 清空全部识别缓存 | 无 | `Response[null]` |
| GET | `/api/v1/music/explore` | `op("music.explore")` | 探索音乐：MusicBrainz 榜单（`chart`）/新发行（`fresh`），豆瓣音乐固定标签浏览 | Query：`page=1`（≥1）、`count=30`（1..100）、`media_source=MusicBrainz`（仅 MusicBrainz/DoubanMusic）、`mode="chart"\|"fresh"`、`entity="recording"\|"album"`、`range_name="this_month"`、`sort_by="listen_count.desc"`、`sort="release_date"`、`days=14`（1..上限常量）、`past=true`、`future=true`、`min_listen_count=0`、`with_cover=false`、`tags=""`、`douban_sort="U"` | `Response[list[MusicInfo]]` |
| GET | `/api/v1/music/album/{album_id}` | `op("music.album.get")` | 专辑（发行组）详情，可指定具体发行版（须属该发行组，失败不改选） | Path `album_id: str`；Query `media_source=MusicBrainz`、`musicbrainz_release_id?`（UUID 正则，仅 MusicBrainz） | `Response[MusicAlbumInfo]`：data 内 `music_type="album"`、`title`、`artists[]`、`tracks: MusicInfo[]`、`releases: MusicRelease[]`、`rating`（十分制）、`rating_votes?` 等 |
| GET | `/api/v1/music/album/{album_id}/related` | `op("music.album.related")` | 查询关联专辑 | Path `album_id`；Query `count=24`（1..100）、`media_source=MusicBrainz` | `Response[list[MusicInfo]]` |
| GET | `/api/v1/music/artist/{artist_id}/albums` | `op("music.artist.albums")` | 按艺术家标准 ID 分页返回专辑/EP/单曲 | Path `artist_id`；Query `page=1`、`count=30`、`album_type?`（album/single/ep/broadcast/other/compilation/soundtrack/live/remix）、`media_source=MusicBrainz` | `Response[list[MusicInfo]]` |
| POST | `/api/v1/music/library/status` | `verify_token` | 批量查询专辑是否已入库（按稳定音乐身份） | Body `MusicLibraryStatusRequest`：`items: MusicInfo[]`（1..500，仅 `music_type=album` 且来源 MusicBrainz/TheAudioDB/DoubanMusic 且带 `media_id`） | `Response[list[MusicLibraryStatus]]`：data 为列表，元素含 `media_source`、`media_id`、`exists` |
| GET | `/api/v1/music/artist/{artist_id}/related` | `op("music.artist.related")` | 查询关联艺术家 | Path `artist_id`；Query `count=24`、`media_source=MusicBrainz` | `Response[list[MusicArtistInfo]]` |
| GET | `/api/v1/music/artist/{artist_id}` | `op("music.artist.get")` | 艺术家详情（未识别 404） | Path `artist_id`；Query `media_source=MusicBrainz` | `Response[MusicArtistInfo]`：data 内 `music_type="artist"`、`name`、`sort_name`、`disambiguation`、`artist_type`、`country`、`area`、`begin_date`/`end_date`/`ended`、`genres[]`、`tags[]`、`aliases[]`、`relation`、`image_url`、`external_links{}`、`album_count` 等 |

**核心字段与语义要点**

- `MusicMeta`（`app/schemas/music.py:15-67`）：音频文件解析结果，含 `music_type?`、`album_type?`、`secondary_types[]`、`bit_depth?`、`sample_rate?`、`bitrate?`、`duration?`、`isrc?`、`media_source?`、`media_id?`、`musicbrainz_release_id?`、`musicbrainz_release_group_id?`、`musicbrainz_release_track_id?`、`original_year?`、`release_year?`、`field_sources{}`。
- `MusicInfo`（`schemas/music.py:68-180`）关键字段：`music_type`（recording/album/artist）、`media_source`/`media_id`、`title`、`artists[]`、`composers[]`、`conductors[]`、`orchestras[]`、`performers{}`、`artist`/`artist_ids[]`/`album`/`album_artist`/`album_id`、`musicbrainz_release_id`/`release_group_id`/`release_track_id`、`album_type`/`secondary_types[]`、`year`/`original_year`/`release_year`/`release_date`、`disc_number`/`track_number`/`total_tracks`/`total_discs`、`duration`、`isrc`、`cover_url`、`lyrics?`、`audio_format`/`audio_lossless`/`audio_quality`（hires/lossless/lossy）/`audio_quality_score`/`audio_specs`/`bit_depth`/`sample_rate`/`bitrate`、`library_category`/`metadata_category`/`category`、`classification?`/`classification_facts{}`、`genres[]`/`tags[]`、`artist_country`、`release_status`、`names[]`/`title_aliases[]`/`album_aliases[]`/`artist_aliases[]`、`detail_link`、`listen_count`、`raw_data{}`、`field_sources{}`、`music_layout?`、`organization_error?`、`overview`、`vote_average`。
- `MusicAlbumInfo`（`schemas/music.py:238-322`）：`musicbrainz_release_id`/`release_group_id`、`total_discs`、`tracks: list[MusicInfo]`、`releases: list[MusicRelease]`、`rating`（十分制）/`rating_votes`、`library_category`/`metadata_category`/`category`、`classification`/`classification_facts`、`detail_link`、`raw_data`。
- `MusicRelease`（`schemas/music.py:221-237`）：`media_id`、`title`、`date`、`year`、`country`、`status`、`packaging`、`formats[]`、`track_count`、`cover_url`。
- `MusicArtistInfo`（`schemas/music.py:323-357`）：`name`、`sort_name`、`disambiguation`、`artist_type`、`gender`、`country`、`area`、`begin_date`、`end_date`、`ended`、`life_span`、`genres[]`、`tags[]`、`aliases[]`、`classification_facts{}`、`relation`、`image_url`、`detail_link`、`external_links{}`、`album_count`、`raw_data{}`。
- 来源约束：`_validate_music_source`（`music.py:81-96`）对 `explore` 额外限制为 `MediaSource.MusicBrainz` / `DoubanMusic`；`album` 的 `musicbrainz_release_id` 仅 MusicBrainz 合法（否则 422）。

#### 1.3.2 AI Agent 与 MCP（34 个端点）

本域包含 6 个模块：`agent`（Agent 会话/任务/运行/流式输出与外部 MCP 客户端配置，16）、`mcp`（对外的 MCP 协议服务，6）、`mcpkey`（个人 MCP 密钥自助/管理员吊销与审计，6）、`openai`（OpenAI 兼容入口，3）、`anthropic`（Anthropic Messages 兼容入口，1）、`llm`（LLM 提供商管理与 OAuth 回调，2）。源码：`agent.py:229-1463`、`mcp.py:1-1177`、`mcpkey.py:60-341`、`openai.py:545-844`、`anthropic.py:70-329`、`llm.py:20-85`；模型 `app/schemas/agent.py:29-780`、`app/schemas/mcp.py:12-306`、`app/schemas/mcpkey.py:13-113`、`app/schemas/openai.py:12-269`、`app/schemas/llm.py:10-96`、`app/schemas/common.py:96-106`。

##### 1.3.2.1 Agent 会话、任务与流式输出（agent，16 个端点，前缀 `/api/v1/message/agent`）

职责：按当前用户隔离的 Agent 会话历史（展示快照）、按钮回调、斜杠命令、附件上传/下载、外部 MCP 服务器配置，以及 Web SSE 流式对话。除附件下载 `GET /file/{file_id}` 使用仅资源令牌的 `require_agent_resource_access`（`agent.py:338`）外，其余端点经 `require_agent_access`（`agent.py:229-1463`）；其中 `/mcp/servers*` 与 `/commands/run` 额外要求超管（`_ensure_superuser`，`agent.py:171-178,235,260,280,640`）。历史协议 v2 通过请求头 `X-MoviePilot-Agent-History: 2` 显式协商（`app/api/dependencies/agent.py:38,66-88`；缺省为 v1；未知版本 400，部署未启用 501）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/message/agent/mcp/servers` | `agent_access`（+超管） | 查询 Agent 外部 MCP 服务器配置 | 无 | `Response[AgentMcpServerListData]`：`servers[]`（`AgentMcpServerConfig`）、`enabled_count`、`total_count` |
| POST | `/api/v1/message/agent/mcp/servers` | `agent_access`（+超管） | 保存外部 MCP 服务器配置列表 | Body `AgentMcpServersSaveRequest`：`servers: AgentMcpServerConfig[]`（`id`、`name`、`enabled=true`、`transport: "stdio"\|"sse"\|"http"\|"streamable_http"`、`description?`、`command?`、`args[]`、`env{}`、`url?`、`headers{}`、`timeout=30`、`tool_prefix?`、`require_admin=true`） | `Response[null]`（`success`/`message`） |
| POST | `/api/v1/message/agent/mcp/servers/test` | `agent_access`（+超管） | 测试外部 MCP 服务器连接并读取工具列表 | Body `AgentMcpServerTestRequest`：`server: AgentMcpServerConfig` | `Response[AgentMcpServerTestResult]`：`success`、`message`、`tools[]`（`name`、`agent_tool_name`、`description`、`input_schema{}`）、`tool_count` |
| GET | `/api/v1/message/agent/file/{file_id}` | `agent_resource_access` | 下载当前用户有效期内 Agent 附件（过期/不存在 404） | Path `file_id: str` | `FileResponse`（原生文件响应，不经统一壳；二进制，`Content-Disposition`） |
| POST | `/api/v1/message/agent/upload` | `agent_access` | 上传 Web Agent 对话附件（超限 413） | Multipart：`file: UploadFile`、`session_id?: Form` | `Response[AgentChatUploadAttachment]`：`kind`、`url`、`download_url?`、`name?`、`mime_type?`、`size?`、`sha256?`、`local_path?`、`ref`、`status="ready"` |
| POST | `/api/v1/message/agent/callback` | `agent_access`（+`X-MoviePilot-Agent-History`） | Web Agent 按钮回调（v1 宽松 / v2 严格绑定轮次与实例） | Body v1 `AgentWebChoiceRequest`：`session_id?`、`callback_data`（非空）、`original_message_id?`、`original_chat_id?`；v2 `AgentHistoryCallbackRequest`：`session_id`、`callback_data`、`original_message_id?`、`original_chat_id?`、`client_turn_id`（UUID）、`expected_display_epoch`（UUID） | `Response[AgentHistoryModernCallbackData \| AgentHistoryTraditionalCallbackData \| AgentWebCallbackData]`（v1 字段：`message`、`already_selected`、`display_message`、`session_id?`、`traditional`、`original_message_id?`、`original_chat_id?`、`choice_selection?`、`feedback?`） |
| GET | `/api/v1/message/agent/commands` | `agent_access` | 列出可用斜杠命令（可选分页） | 无（兼容分页 `page`/`count`） | `Response[list[AgentWebCommandInfo]]`：`command`、`description`、`category`、`type`、`pid?` |
| POST | `/api/v1/message/agent/commands/run` | `agent_access` + `verify_token`（+超管） | 触发斜杠命令进入事件队列 | Body `AgentCommandRunRequest`：`command: str`（完整斜杠命令）；Header `X-MoviePilot-Agent-Channel?`、`X-MoviePilot-Agent-Source?` | `Response[AgentCommandRunData]`：`message`、`command`（规范化）、`command_desc`、`plugin_id?` |
| GET | `/api/v1/message/agent/sessions` | `agent_access` | 分页列出当前用户可访问的 Agent 会话 | Query `page=1`（≥1）、`count=30`（≥1） | `Response[list[AgentChatSessionSummary]]`：`id?`、`session_id`、`client_session_id?`、`title?`、`channel?`、`source?`、`user_id?`、`username?`、`original_chat_id?`、`message_count`、`created_at?`、`updated_at?` |
| GET | `/api/v1/message/agent/history-capabilities` | `agent_access` | 查询部署可协商的完整历史协议版本 | 无 | `Response[AgentHistoryCapabilities]`：`history_versions: [2]`（空列表表示未启用） |
| POST | `/api/v1/message/agent/sessions/prepare` | `agent_access`（+版本头） | 创建或打开会话身份（v2 准备，不接受业务输入） | Body `AgentHistoryPrepareRequest`：`session_id`（非空白）、`continue_from?`（`AgentChannelHistorySource`：`session_id`、`display_epoch`、`display_revision`） | `Response[AgentHistorySessionDetail]`：会话摘要 + `messages[]`、`is_processing`、`history_meta`（`version`、`display_epoch`、`display_revision`、`turn_receipts[]`） |
| GET | `/api/v1/message/agent/sessions/{session_id}` | `agent_access`（+版本头） | 会话详情：v1 展示快照 / v2 严格同行历史 | Path `session_id: str`；Query `client_turn_id[]`（v2，最多 100 个不同 UUID，重复 422） | `Response[AgentChatSessionDetail \| AgentHistorySessionDetail]`（v1：`messages: AgentChatMessage[]`、`is_processing`；v2 追加 `history_meta`） |
| PUT | `/api/v1/message/agent/sessions/{session_id}/display` | `agent_access`（+版本头） | 全量替换展示消息与标题（v2 按实例+版本 CAS，冲突 409/428） | Body v1 `AgentChatDisplaySaveRequest`：`messages: AgentChatMessage[]`、`title?`；v2 `AgentHistoryDisplaySaveRequest`：`title?`、`messages[]`、`expected_display_epoch`（UUID）、`expected_display_revision`（十进制字符串） | `Response[AgentChatSessionSummary \| AgentHistorySessionDetail]` |
| DELETE | `/api/v1/message/agent/sessions/{session_id}` | `agent_access` | 删除会话（无权访问返回 `success=false`） | Path `session_id: str` | `Response[null]` |
| POST | `/api/v1/message/agent/sessions/{session_id}/stop` | `agent_access` | 停止该会话正在执行的任务 | Path `session_id: str` | `Response[AgentSessionStopData]`：`stopped: bool` |
| POST | `/api/v1/message/agent/stream` | `agent_access`（+版本头） | Web Agent 流式对话（SSE） | Body v1 `AgentWebChatRequest`：`text=""`、`display_text?`、`session_id?`、`images[]?`、`audio_refs[]?`、`files[]?`（`ref`、`name?`、`mime_type?`、`size?`、`local_path?`、`status?`）、`choice_selection?`、`original_message_id?`、`original_chat_id?`、`echo_user=true`；v2 `AgentHistoryStreamRequest`：`session_id`、`client_turn_id`（UUID）、`expected_display_epoch`（UUID）、`text`、`display_text?`、`images?`、`audio_refs?`、`files?`、`choice_selection?`、`original_message_id?`、`original_chat_id?`、`echo_user=true` | `text/event-stream`（SSE `StreamingResponse`，不经统一壳）。v1 帧：`data: {"type": <event>, ...}`（`error` 帧附 `message_i18n`），敏感确认帧为命名事件 `event: interaction-protected`，结束帧 `type=done`；v2 首帧为轮次回执（`replayed`/`admitted`），重复请求仅回放回执；响应头可含 `X-MoviePilot-Agent-Control`（`agent.py:297-320,1200-1310,1425-1463`） |

##### 1.3.2.2 MCP 协议服务（mcp，6 个端点，前缀 `/api/v1/mcp`）

职责：对外暴露 MCP 工具发现/调用/JSON-RPC 2.0 端点及 Streamable HTTP 会话终止。源码：`app/api/endpoints/mcp.py:67-1177`；模型 `app/schemas/mcp.py:12-306`；鉴权 `app/api/dependencies/mcpkey.py:310-362`。**协议要点**：
- 传输：HTTP POST `/api/v1/mcp` 承载 JSON-RPC 2.0（单请求单响应 JSON），`initialize` 响应头签发 `Mcp-Session-Id`，`DELETE /api/v1/mcp` 终止会话；`Origin` 头按 Streamable HTTP 规范校验（同源/回环/`APP_DOMAIN`，否则 403，`mcpkey.py:84-132`）。**本版本 `mcp.py` 未实现 SSE 流式 GET 端点**（无 `text/event-stream` 响应；源码未明确提供 SSE 传输，工具调用为同步 JSON 结果）。
- 统一壳：JSON-RPC 端点 `POST /api/v1/mcp` 显式 `openapi_extra={RAW_RESPONSE_OPENAPI_KEY: True}` 强制 raw（返回 `JSONResponse`/204，不经 `Response[T]`）；同模块 REST 端点 `GET /tools`、`GET /tools/{tool_name}`、`GET /tools/{tool_name}/schema` 由 `ResponseAPIRouter` 包装为 `Response[list[McpToolInfo]]`、`Response[McpToolInfo]`、`Response[McpJsonSchema]`，`POST /tools/call` 已显式声明 `Response[ToolCallData]`。
- 方法分派（`mcp.py:797-826`）：`initialize`（版本协商，支持 `2025-11-25`/`2025-06-18`/`2024-11-05`，默认 `2025-11-25`；返回 `protocolVersion`、`capabilities.tools.listChanged=false`、`capabilities.logging`、`serverInfo{name:"MoviePilot",version,description}`、`instructions`）、`notifications/initialized`（无 `id` 返回 204，带 `id` 返回 JSON-RPC 400 `-32600`）、`tools/list`、`tools/call`、`ping`；未知方法 `-32601`，解析失败 `-32700`，非法请求 `-32600`，参数错误 `-32602`，内部错误 `-32603`。
- 工具描述：`tools/list` 每项 `{name, description, inputSchema(JSON Schema), annotations{readOnlyHint, destructiveHint, idempotentHint, openWorldHint}}`；请求头 `X-MCP-Schema-Mode: full|compact` 控制 schema 投影（`mcp.py:90-93,294-300`）。`tools/call` 返回 `{content:[{type:"text", text}], isError?}`。
- 鉴权：`verify_mcp_access` 接受全局 `API_TOKEN`（管理员级集成，只读由 `MCP_API_TOKEN_WRITE_ENABLE` 决定）或个人 `mpm_` 前缀 MCP 密钥（每次请求实时校验用户启用/最新权限/密钥只读与 `scopes` 子集/限流）；`API_TOKEN_LABEL`、`X-MCP-Client-Id`、`Mcp-Session-Id` 用于归因；全部工具调用写脱敏审计（`mcp_audit.jsonl`，写操作记 `agentinvocation` 回执）；响应统一带 `Cache-Control: no-store, private`。
- 工具权限：个人密钥受 `MCP_NON_ADMIN_ALLOWED_TOOLS` 与 `scopes` 裁剪（`mcp.py:639-653`）；调用前经宿主策略解析 `operation_id`/副作用/只读拒绝。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/mcp` | `mcp_access`（`principal` 可空） | MCP JSON-RPC 2.0 统一端点（`initialize`/`notifications/initialized`/`tools/list`/`tools/call`/`ping`） | Body `McpJsonRpcRequest`：`jsonrpc:"2.0"`、`id?: str\|int`、`method`、`params{}`（`initialize`：`protocolVersion`、`capabilities{}`、`clientInfo{name,version?}`；`tools/call`：`name`、`arguments{}`） | 裸 `McpJsonRpcResponse`（`openapi_extra={RAW_RESPONSE_OPENAPI_KEY: True}` 强制 raw，不经统一壳）：成功 `{jsonrpc:"2.0", id, result}`（`initialize` 结果见上；`tools/list`：`{tools:[McpToolInfo]}`；`tools/call`：`{content:[{type:"text",text}], isError?}`；`ping`：`{}`）；失败 `{jsonrpc:"2.0", id, error:{code,message,data?}}`；通知 204；`initialize` 响应头 `Mcp-Session-Id` |
| DELETE | `/api/v1/mcp` | `mcp_access` | 终止 MCP Streamable HTTP 会话（清理 `Mcp-Session-Id` 绑定，无状态模式亦 204） | Header `Mcp-Session-Id`（可选） | 204 无正文（`response_class=Response`，不经统一壳） |
| GET | `/api/v1/mcp/tools` | `mcp_access` | REST 列出当前主体可见工具（受权限/只读/`compact` 裁剪，支持兼容分页） | 无（`page`/`count` 可选） | `Response[list[McpToolInfo]]`：data 为列表，元素含 `name`、`description`、`inputSchema`、`annotations?` |
| POST | `/api/v1/mcp/tools/call` | `mcp_access` | REST 调用单个 MCP 工具（写操作审计与回执） | Body `ToolCallRequest`：`tool_name: str`、`arguments: Dict[str, JsonData]` | `Response[ToolCallData]`：`data.result: str` |
| GET | `/api/v1/mcp/tools/{tool_name}` | `mcp_access` | REST 查询单个工具摘要（未找到 404） | Path `tool_name: str` | `Response[McpToolInfo]`：data 内 `name`、`description`、`inputSchema`、`annotations?` |
| GET | `/api/v1/mcp/tools/{tool_name}/schema` | `mcp_access` | REST 获取工具完整 `inputSchema`（JSON Schema；未找到 404） | Path `tool_name: str` | `Response[McpJsonSchema]`：data 为 JSON Schema（`dict[str, JsonData]` 根模型） |

##### 1.3.2.3 个人 MCP 密钥与审计（mcpkey，6 个端点，前缀 `/api/v1/mcp/keys` + `/api/v1/mcp/audit`）

职责：本地网页用户自助创建/列出/吊销个人 MCP API 密钥（`mpm_` 前缀，明文仅创建时返回一次），本地超管查看/吊销他人密钥，以及本地超管检索脱敏 MCP 审计日志。源码：`app/api/endpoints/mcpkey.py:60-341`；模型 `app/schemas/mcpkey.py:13-113`、`app/schemas/mcp.py:65-108`；鉴权 `mcpkey.py:46-73`（`_require_local_web_user`/`_require_local_web_superuser`/`_require_local_web_superuser_for_audit`，均基于 `get_current_active_user`/`get_current_active_superuser` 并拒绝渠道令牌与 API_TOKEN）。密钥管理响应带 `MCP_KEY_CACHE_HEADERS`（`Cache-Control: no-store, private`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/mcp/keys` | `local_web_user` | 列出当前用户个人 MCP 密钥（脱敏，不含明文/摘要；全量返回） | 无（兼容分页参数被忽略） | `Response[list[McpApiKeyInfo]]`：`key_id`（UUID）、`name`、`key_prefix`、`read_only`、`scopes?`（discovery/search/subscribe/manage）、`created_at`、`expires_at?`、`last_used_at?`、`is_expired` |
| POST | `/api/v1/mcp/keys` | `local_web_user` | 创建当前用户个人 MCP 密钥（明文仅本次返回） | Body `McpApiKeyCreateRequest`（`extra="forbid"`）：`name`（1..64，去空白非空）、`expires_in_days?`（1..3650，空=永不过期）、`read_only=false`、`scopes?`（空列表视为继承账号实时权限） | `Response[McpApiKeyCreated]`：`McpApiKeyInfo` 全部字段 + `secret`（完整 `mpm_` 密钥，仅一次） |
| DELETE | `/api/v1/mcp/keys/{key_id}` | `local_web_user` | 吊销当前用户自己的密钥 | Path `key_id: UUID` | `Response[null]` |
| GET | `/api/v1/mcp/keys/users/{user_id}` | `local_web_superuser` | 管理员列出指定用户的 MCP 密钥 | Path `user_id: int`（兼容分页） | `Response[list[McpApiKeyInfo]]` |
| DELETE | `/api/v1/mcp/keys/users/{user_id}/{key_id}` | `local_web_superuser` | 管理员吊销指定用户的密钥 | Path `user_id: int`、`key_id: UUID` | `Response[null]` |
| GET | `/api/v1/mcp/audit` | `local_web_superuser_audit` | 检索脱敏 MCP 调用审计日志（倒序） | Query：`only_writes=false`、`auth_mode?`（admin_integration/user_key）、`tool_name?`、`operation_id?`、`client_id?`、`session_id?`、`outcome?`、`since?`（ISO-8601，非法 422）、`limit`（默认 `MCP_AUDIT_DEFAULT_QUERY_LIMIT`，1..200） | `Response[McpAuditListData]`：`items[]`（`timestamp`、`invocation_id`、`auth_mode`、`token_label?`、`key_id?`、`key_name?`、`user_id?`、`username?`、`session_id`、`mcp_session_id?`、`client_id?`、`client_name?`、`client_version?`、`client_ip?`、`user_agent?`、`transport: jsonrpc\|rest`、`tool_name`、`operation_id?`、`effect`、`is_write`、`read_only`、`outcome`、`duration_ms`、`input_summary`）、`has_more` |

##### 1.3.2.4 OpenAI 兼容入口（openai，3 个端点，前缀 `/api/v1/openai/v1`）

职责：以实例 `API_TOKEN` 认证受信客户端（`Authorization: Bearer <API_TOKEN>`，认证通过按管理员级 Agent 集成），提供 OpenAI Models、Chat Completions 与 Responses 兼容接口，请求交给宿主 Agent 执行。源码：`app/api/endpoints/openai.py:545-844`；模型 `app/schemas/openai.py:12-205`；固定模型标识 `MODEL_ID="moviepilot-agent"`（`openai.py:67`）。鉴权失败返回 OpenAI 错误壳 `{error:{message,type,param?,code?}}`（401 `invalid_api_key`）；Agent 不可用 503、队列满 429。本模块使用 plain `APIRouter`（`openai.py:65`），响应为 OpenAI 协议原生 JSON/SSE，不经统一壳（表中“裸”即此意）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/openai/v1/models` | `openai_bearer_scheme`（Bearer 须等于实例 `API_TOKEN`） | 列出可用模型目录 | 无 | 裸 `OpenAIModelListResponse`：`object="list"`、`data[]`（`id`、`object="model"`、`created`、`owned_by="moviepilot"`） |
| POST | `/api/v1/openai/v1/chat/completions` | `openai_bearer_scheme`（Bearer 须等于实例 `API_TOKEN`） | OpenAI Chat Completions 兼容生成 | Body `OpenAIChatCompletionsRequest`（`extra="allow"`）：`model?`、`messages[]`（`role`、`content: JsonData`、`name?`）、`user?`、`stream=false` | 非流式裸 `OpenAIChatCompletionResponse`：`id`、`object="chat.completion"`、`created`、`model`、`choices[]`（`index`、`message{role,content}`、`finish_reason`）、`usage{prompt_tokens,completion_tokens,total_tokens}`；`stream=true` 为 SSE，`chat.completion.chunk` 分片（`openai.py:355-410`）；错误为 `OpenAIErrorResponse` |
| POST | `/api/v1/openai/v1/responses` | `openai_bearer_scheme`（Bearer 须等于实例 `API_TOKEN`） | OpenAI Responses 兼容生成 | Body `OpenAIResponsesRequest`（`extra="allow"`）：`model?`、`input: JsonData`、`instructions?`、`user?`、`stream=false` | 非流式裸 `OpenAIResponsesResponse`：`id`、`object="response"`、`created_at`、`status`、`model`、`output[]`（`id`、`type="message"`、`status`、`role`、`content[]`（`type="output_text"`、`text`、`annotations[]`））、`error?`、`incomplete_details?`、`usage` |

##### 1.3.2.5 Anthropic Messages 兼容入口（anthropic，1 个端点，前缀 `/api/v1/anthropic/v1`）

职责：Anthropic Messages 协议兼容，请求交给宿主 Agent 执行；以实例 `API_TOKEN` 通过 `x-api-key` 请求头认证（管理员级 Agent 集成）。源码：`app/api/endpoints/anthropic.py:70-329`；模型 `app/schemas/openai.py:206-269`；固定模型标识复用 `MODEL_ID`。错误壳 `{type:"error", error:{type,message}}`（401 `authentication_error`、400、422、429 `rate_limit_error`、500/503 `api_error`）。本模块使用 plain `APIRouter`（`anthropic.py:54`），响应为 Anthropic 协议原生 JSON/SSE，不经统一壳。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/anthropic/v1/messages` | `anthropic_api_key_header`（`x-api-key` 须等于实例 `API_TOKEN`） | Anthropic Messages 兼容生成 | Body `AnthropicMessagesRequest`（`extra="allow"`）：`model?`、`messages[]`（`role`、`content: JsonData`）、`system?`、`max_tokens?=1024`、`stream=false`；Header `anthropic-version?` | 非流式裸 `AnthropicMessagesResponse`：`id`（`msg_` 前缀）、`type="message"`、`role="assistant"`、`content[]`（`type="text"`、`text`）、`model`、`stop_reason="end_turn"`、`stop_sequence?`、`usage{input_tokens,output_tokens}`；`stream=true` 为命名 SSE：`message_start`、`content_block_start`、`content_block_delta`、`content_block_stop`、`message_stop`、`error`（`anthropic.py:163-219`） |

##### 1.3.2.6 LLM 提供商管理（llm，2 个端点，前缀 `/api/v1/llm`）

职责：LLM 提供商统一管理（目录查询/动作透传）与浏览器回跳型 OAuth 提供商回调。源码：`app/api/endpoints/llm.py:20-85`；请求模型复用 `app/schemas/common.py:96-106` 的 `ManageRequest{target, action, params{}}`。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/llm/manage` | `superuser_async` | LLM 提供商统一管理（目录查询返回列表，其余动作返回映射） | Body `ManageRequest`：`target: str`、`action: str`、`params: Dict[str, Any]` | `Response[list[dict] \| dict]`（动作语义由目标模块解释） |
| GET | `/api/v1/llm/provider-auth/callback/{provider_id}` | 无显式依赖（OAuth 回跳入口，靠 `state` 校验，源码见 `llm.py:68-85`） | 处理需浏览器回跳的 OAuth 提供商回调（ChatGPT 等） | Path `provider_id: str`；Query `code?`、`state?`、`error?`、`error_description?` | `HTMLResponse`（原生授权结果页，不经统一壳） |

#### 1.3.3 插件管理与表单 Schema（plugin 组，51 个端点）

职责：插件清单/市场/安装/卸载/重载/配置读写、插件来源身份与换源、插件文件夹、插件分身（clone）、实例启用与默认目标、实例彻底清理、实例日志等级、插件静态资源与运行能力、插件持久化数据诊断。源码：`app/api/endpoints/plugin.py:101-1113`（34）、`pluginclone.py:20-121`（2）、`pluginfolder.py:22-172`（8，经 `plugin.py:101` 并入 `/api/v1/plugin`）、`plugininstance.py:20-60`（1）、`pluginloglevel.py:15-84`（3）、`plugintarget.py:20-105`（3）；模型 `app/schemas/plugin.py:21-868`；表单契约 `app/sdk/plugin/base.py:132-190`。宿主内置模块目录（`module`，4 个端点，真实前缀 `/api/v1/system`）归 1.1.9 小节。

**表单 Schema 与配置读写要点（重点）**

- `GET /api/v1/plugin/form/{plugin_id}`（`plugin.py:670-709`）经统一壳包装为 `Response[dict]`，其 `data` 为 `{render_mode, conf, model}`：
  - `render_mode`：`plugin_instance.get_render_mode()` 的首值，默认 `"vuetify"`，Vue 插件为 `"vue"`（`app/sdk/plugin/base.py:132-141`；Vue 模式第二值为 `dist` 相对路径，表单端点不返回该值）。
  - `conf`：`plugin_instance.get_form()` 返回的**表单 Schema 列表**（`Optional[List[Dict[str, Any]]]`），即前端 Vuetify 组件定义数组（每项含 `component`、`props`、`rules` 等由插件声明；宿主不定义固定字段集，源码未明确统一子结构，见 `base.py:162-169`）。Vue 渲染模式下 `conf` 通常为 `null`，由前端加载 Vue 组件。
  - `model`：`{**默认值字典, **(已保存配置 or {})}`，宿主把 `get_form()` 返回的默认值与 `get_plugin_config(plugin_id)` 合并，保证 `v-show` 等表达式引用的配置键一定存在（`plugin.py:693-700`）。
  - 字段类型/默认值/校验规则（如必填、正则、数值范围）**完全由插件 `get_form()` 的 `conf` 与 `model` 声明**；宿主保存时不做字段级 Schema 校验，只做整份 JSON 持久化与初始化回调。`get_form()` 抛异常时返回 `{}`（`plugin.py:701-708`）；插件不存在/未加载 404。
- 页面 Schema：`GET /api/v1/plugin/page/{plugin_id}`（`plugin.py:711-733`）经统一壳包装为 `Response[dict]`，`data` 为 `{"render_mode", "page": [...]}`，`page` 来自 `plugin_instance.get_page()`（Vuetify 元素列表；异常时返回 `{}`，未加载 404）。
- 配置读写：`GET /api/v1/plugin/{plugin_id}`（`plugin.py:1040-1048`）经统一壳包装为 `Response[dict]`（`data` 为已保存配置的 JSON 对象）；`PUT /api/v1/plugin/{plugin_id}`（`plugin.py:1050-1062`）以**整个请求体**为配置对象（函数参数 `conf: dict[str, Any]`），空对象且已有配置时拒绝覆盖并返回 `success=false`，保存后执行 `_initialize` 与注册刷新（`app/application/plugin/config.py:130-143`）；`GET /api/v1/plugin/reset/{plugin_id}`（`plugin.py:826-853`）补偿通知后停实例、删除配置与持久化数据、重建运行态。
- 插件**持久化数据**与配置分离：`GET /api/v1/plugin/runtime/{plugin_id}/data`（`plugin.py:992-1015`）经 `PluginDataQueryService.query(plugin_id, key?, max_chars?)`（`app/application/plugin/data.py:127-180`）读取单键或全部数据，经统一壳包装为 `Response[JsonObject]`（`data` 含插件快照 + `key`、`found`、`truncated`、`total_chars`、`returned_chars`、`value`/`preview` 的投影）；`.../data/summary`（`plugin.py:1017-1038`）经统一壳包装为 `Response[PluginDataSummary]`（`data` 不含原值：`count`、`total_chars`、`keys[]`：`key`、`value_type`、`serialized_chars?`、`sensitive`、`keys_truncated`）。
- 仪表板/小组件 Schema：`GET /api/v1/plugin/dashboard/{plugin_id}` 与 `/{plugin_id}/{key}`（`plugin.py:747-782`）经统一壳包装为 `Response[PluginDashboard]`（`data` 继承 `Plugin`，追加 `name?`、`key?`、`render_mode`、`attrs{}` 全局配置、`cols{}` 列配置、`elements[]` 元素与数据）；`GET /api/v1/plugin/widgets/{plugin_id}`（`plugin.py:803-824`）经统一壳包装为 `Response[JsonObject | null]`（`data` 为插件声明的原始小组件快照，未声明专属方法时由仪表板投影）；`/widgets/meta` 返回 `Response[list[PluginWidgetMetaItem]]`（`data` 元素为 `PluginWidgetMetaItem{plugin_id, plugin_name, key, name, description?, kind: metrics\|list\|poster\|nowPlaying\|custom, source: widget\|dashboard, has_page}`（`schemas/plugin.py:850-868`）。
- 实例模型：`PluginInstance{instance_id, source_plugin_id, plugin_name?, plugin_desc?, plugin_icon?, is_default_target, is_enabled}`（`schemas/plugin.py:91-130`）；插件模型 `Plugin` 关键字段：`id`、`plugin_name`、`plugin_desc`、`plugin_icon`、`plugin_version`、`plugin_label`、`plugin_author`、`author_url`、`plugin_readme`、`plugin_config_prefix`、`plugin_order`、`auth_level`、`installed`、`state`、`runtime_status`、`has_page`、`has_update`、`update_candidate?`、`source_binding_status`、`system_version_compatible`/`system_version_message`、`runtime_compatible`/`runtime_message`、`release`、`is_local`、`repo_url`、`install_count`、`history{}`、`add_time`、`plugin_public_key`、`source_plugin_id`、`is_instance`、`instance_mode`、`is_default_target`、`is_enabled`、`log_level_effective`。

##### 1.3.3.1 plugin（34 个端点，前缀 `/api/v1/plugin`）

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/plugin/` | `superuser_async` | 插件清单（已装/市场/全部，支持检索、分页、限量；市场依赖失败 424） | Query：`state="all"`（installed/market/all）、`force=false`、`query?`、`max_results?`（1..200）、`page`/`count` | `Response[list[Plugin]]`；响应头 `X-Total-Count` |
| GET | `/api/v1/plugin/installed` | `superuser_async` | 已安装插件 ID 列表 | 可选分页（`page`/`count`） | `Response[list[str]]` |
| GET | `/api/v1/plugin/runtime` | `superuser_async` | 插件运行时收敛状态与刷新代次 | 无 | `Response[PluginRuntimeSummary]`：data 内 `ready`、`generation`、`pending_count`、`failed_count`、`restart_required_plugin_ids[]`、`gil_enabled_plugin_ids[]`、`active_operation?`（`operation`、`plugin_id?`、`hook?`、`elapsed_seconds`、`hook_elapsed_seconds`） |
| GET | `/api/v1/plugin/readme/{plugin_id}` | `superuser_async` | 插件使用说明外链入口（不返回远端正文） | Path `plugin_id`；Query `repo_url`（必填，≤2048） | `Response[PluginDocumentation]`：data 内 `url?` |
| GET | `/api/v1/plugin/history/{plugin_id}` | `superuser_async` | 插件更新说明/历史 | Path `plugin_id`；Query `force=true` | `Response[Plugin]`：data 为 `Plugin`（含 `history{}`、`has_update`、`update_candidate?`） |
| GET | `/api/v1/plugin/releases/{plugin_id}` | `superuser_async` | 查询 GitHub Release 可安装版本 | Path `plugin_id`；Query `repo_url?=""`、`force=false` | `Response[PluginReleaseData]`：data 内 `release_supported`、`latest_version?`、`current_version?`、`items[]`（`version`、`tag_name`、`name`、`published_at?`、`body`、`asset_name`、`is_latest`、`is_current`） |
| GET | `/api/v1/plugin/statistic` | `op("plugin.statistics")` | 插件安装统计 | 无 | `Response[JsonObject]`：data 为统计映射 |
| GET | `/api/v1/plugin/rating` | `superuser_async` | 批量查询插件评分 | Query `plugin_ids?`（逗号分隔） | `Response[PluginRatingMap]`：data 内 `{plugin_id: {plugin_id, average_rating, rating_count, user_rating?}}` |
| GET | `/api/v1/plugin/rating/{plugin_id}` | `superuser_async` | 查询单插件评分 | Path `plugin_id` | `Response[PluginRating]`：data 内 `plugin_id`、`average_rating`、`rating_count`、`user_rating?` |
| POST | `/api/v1/plugin/rating/{plugin_id}` | `superuser_async` | 提交/更新当前实例评分（未安装 400） | Path `plugin_id`；Body `PluginRatingRequest`：`rating`（0.1..5.0，0.1 步进） | `Response[PluginRating]` |
| POST | `/api/v1/plugin/reload/{plugin_id}` | `superuser` | 重载插件（重新加载命令、定时任务与动态 API） | Path `plugin_id` | `Response[null]`（失败 `success=false`） |
| GET | `/api/v1/plugin/install/{plugin_id}` | `superuser_async` | 安装插件（可选仓库地址/Release 版本/强制） | Path `plugin_id`；Query `repo_url?`、`release_version?`、`force=false` | `Response[PluginInstallOutcome]`：`restart_required` |
| GET | `/api/v1/plugin/source/{plugin_id}` | `superuser_async` | 读取插件来源身份投影 | Path `plugin_id` | `Response[PluginSourceIdentity]`：`plugin_id`、`trusted_source_type`、`trusted_source_key?`、`binding_basis`、`payload_source_type`、`payload_source_key?`、`revision` |
| GET | `/api/v1/plugin/source/{plugin_id}/options` | `superuser_async` | 读取在线来源候选与准入状态 | Path `plugin_id`；Query `force=false` | `Response[PluginSourceOptions]`：`plugin_id`、`inventory_complete`、`selection_status`（selected/unavailable/conflict/incomplete）、`selection_reason`、`identity?`、`candidates[]`（`source_type`、`source_key?`、`repo_url?`、`package_generation`、`plugin_version?`） |
| POST | `/api/v1/plugin/source/{plugin_id}/install` | `superuser_async` | 为未绑定插件按明确在线来源安装（不承担换源） | Path `plugin_id`；Body `PluginSourceInstallRequest`：`repo_url`、`release_version?`、`force=false` | `Response[PluginInstallOutcome]` |
| POST | `/api/v1/plugin/source/{plugin_id}` | `superuser_async` | 按身份 `revision` 显式换源 | Path `plugin_id`；Body `PluginSourceChangeRequest`：`repo_url`、`expected_revision`（≥1）、`release_version?` | `Response[PluginInstallOutcome]` |
| GET | `/api/v1/plugin/remotes` | 无 Depends；Query `token` 须等于 `"moviepilot"` 否则 403（`plugin.py:636-644`） | 获取插件联邦组件（remotes）列表 | Query `token`（必填）、`page`/`count` | `Response[list[PluginRemoteInfo]]`：data 为列表，元素含 `id`、`url`、`name`、`source_plugin_id?`、`version?`、`bundle_hash?` |
| GET | `/api/v1/plugin/sidebar_nav` | `verify_token` | 已启用 Vue 插件声明的侧栏导航项 | 可选分页（忽略） | `Response[list[PluginSidebarNavItem]]`：data 为列表，元素含 `plugin_id`、`nav_key`、`title`、`icon`、`section`、`permission`、`order` |
| GET | `/api/v1/plugin/agent_pets` | `agent_access` | 已启用 Vue 插件声明的 Agent 助手形象 | 可选分页（忽略） | `Response[list[PluginAgentPet]]`：data 为列表，元素含 `plugin_id`、`source_plugin_id`、`plugin_name`、`key`、`name`、`description?`、`mode`（stage/renderer）、`component`、`api_version`、`plugin_version?`、`remote_url`、`preview_url?`、`avatar_url?`、`bubbles?`、`random_actions?` |
| GET | `/api/v1/plugin/form/{plugin_id}` | `superuser` | 获取插件配置表单 Schema 与合并后的 model（未加载 404；异常返回 `{}`） | Path `plugin_id` | `Response[dict]`：data 为对象，含 `render_mode`、`conf`（Vuetify 组件列表或 null）、`model`（默认值+已存配置） |
| GET | `/api/v1/plugin/page/{plugin_id}` | `superuser` | 获取插件数据页面 Schema（未加载 404；异常返回 `{}`） | Path `plugin_id` | `Response[dict]`：data 为对象，含 `render_mode`、`page`（Vuetify 元素列表） |
| GET | `/api/v1/plugin/dashboard/meta` | `superuser` | 所有插件仪表板元信息 | 可选分页（忽略） | `Response[list[PluginDashboardMetaItem]]`：data 为列表，元素含 `id`、`name?`、`key?` |
| GET | `/api/v1/plugin/dashboard/{plugin_id}/{key}` | `superuser` | 指定 key 的插件仪表板配置（未启用 404 / 异常 500） | Path `plugin_id`、`key`；Header `user-agent?` | `Response[PluginDashboard]`：data 为 `PluginDashboard`（`Plugin` 字段 + `name?`、`key?`、`render_mode`、`attrs{}`、`cols{}`、`elements[]`） |
| GET | `/api/v1/plugin/dashboard/{plugin_id}` | `superuser` | 插件仪表板（等价 `key=""`） | Path `plugin_id`；Header `user-agent?` | `Response[PluginDashboard]` |
| GET | `/api/v1/plugin/widgets/meta` | `superuser` | 已启用插件桌面小组件元信息 | 可选分页（忽略） | `Response[list[PluginWidgetMetaItem]]` |
| GET | `/api/v1/plugin/widgets/{plugin_id}` | `superuser` | 单插件桌面小组件原始快照（未声明专属方法时投影仪表板；404/500） | Path `plugin_id`；Query `key=""` | `Response[JsonObject \| null]` |
| GET | `/api/v1/plugin/reset/{plugin_id}` | `superuser` | 重置插件配置与数据（停实例、删配置/数据、重建运行态） | Path `plugin_id` | `Response[null]` |
| GET | `/api/v1/plugin/file/{plugin_id}/{filepath:path}` | `_verify_plugin_static_file_access`（`plugin.py:160-202`：登录令牌/资源 Cookie；匿名 remote 组件例外） | 插件静态资源（支持 ETag/Last-Modified 条件请求 304，路径穿越 403） | Path `plugin_id`、`filepath` | `FileResponse`（原生文件响应，不经统一壳；按扩展名设置 `application/javascript`/`text/css`/`application/octet-stream` 等） |
| GET | `/api/v1/plugin/runtime/capabilities` | `superuser_async` | 运行中插件注册的命令/动作/定时服务能力 | Query `plugin_id?` | `Response[PluginRuntimeCapabilities]`：`commands[]`（`cmd`、`desc?`、`plugin_id?`）、`actions[]`（`plugin_id?`、`plugin_name?`、`actions[{id, name?}]`）、`services[]`（`id`、`name?`、`plugin_id?`） |
| GET | `/api/v1/plugin/runtime/{plugin_id}/data` | `superuser_async` | 读取插件持久化数据（单键或全部，大结果裁剪预览） | Path `plugin_id`；Query `key?`、`max_chars?` | `Response[JsonObject]`（插件快照字段 + `key?`、`found?`、`truncated?`、`total_chars?`、`returned_chars?`、`value`/`preview`） |
| GET | `/api/v1/plugin/runtime/{plugin_id}/data/summary` | `superuser_async` | 插件持久化数据诊断摘要（不含原值） | Path `plugin_id` | `Response[PluginDataSummary]`：`plugin_id`、`plugin_name?`、`plugin_version?`、`state?`、`count`、`total_chars`、`keys[]`（`key`、`value_type`、`serialized_chars?`、`sensitive`）、`keys_truncated` |
| GET | `/api/v1/plugin/{plugin_id}` | `superuser_async` | 读取插件已保存配置 | Path `plugin_id` | `Response[dict]`：data 为已保存配置的 JSON 对象 |
| PUT | `/api/v1/plugin/{plugin_id}` | `superuser` | 保存插件配置（整份提交；空对象拒绝覆盖已有配置） | Path `plugin_id`；Body 原始 JSON 对象（`conf: dict[str, Any]` 即整个请求体） | `Response[null]` |
| DELETE | `/api/v1/plugin/{plugin_id}` | `superuser` | 卸载插件（有分身时拒绝；本体停用并保留业务参数；从文件夹移除） | Path `plugin_id` | `Response[null]`（失败 `success=false`） |

##### 1.3.3.2 pluginclone（2 个端点，前缀 `/api/v1/plugin/clone`）

职责：插件分身的创建/恢复与可恢复清单；路由直接注册在 `plugin.router`（`pluginclone.py:20-121`），由 `routers.py:104` 的 `/plugin` 前缀暴露。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/plugin/clone/{plugin_id}/restorable` | `superuser` | 列出该插件可恢复的已停用分身（兼容分页，`X-Total-Count`） | Path `plugin_id`；Query `page`/`count` | `Response[list[PluginRestorableInstance]]`：data 为列表，元素含 `instance_id`、`suffix`、`plugin_name?`、`plugin_desc?`、`has_config` |
| POST | `/api/v1/plugin/clone/{plugin_id}` | `superuser` | 创建新分身或恢复历史分身并注册定时任务/路由 | Path `plugin_id`；Body `PluginCloneRequest`：`suffix?`（≤20，`^[A-Za-z0-9]+$`）、`name=""`、`description=""`、`icon?`、`version?`、`restore_previous=true` | `Response[PluginCloneOutcome]`：`instance_id`（注册定时/路由失败时 `success=false` 但 `data` 仍含已创建分身） |

##### 1.3.3.3 pluginfolder（8 个端点，前缀 `/api/v1/plugin/folders`，经 `plugin.py:101` extend）

职责：插件文件夹分组的读取、整体保存、增量新建/删除/修改、插件顺序条件更新与插件归属；模型 `PluginFoldersData = {folderName: string[] | PluginFolderConfigData{plugins[], order?, icon?, color?, gradient?, background?, show_icon?}}`、`PluginFolderUpdateRequest{new_name?, icon?, color?, gradient?, background?, show_icon?}`、`PluginFolderPluginsUpdateRequest{plugins[], expected_plugins?}`（`schemas/plugin.py:761-839`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/plugin/folders` | `superuser_async` | 获取插件文件夹分组配置 | 无 | `Response[PluginFoldersData]` |
| POST | `/api/v1/plugin/folders` | `superuser_async` | 整体保存文件夹配置 | Body `PluginFoldersData` | `Response[null]` |
| POST | `/api/v1/plugin/folders/{folder_name}` | `superuser_async` | 新建文件夹 | Path `folder_name: str` | `Response[null]`（失败 `success=false`） |
| DELETE | `/api/v1/plugin/folders/{folder_name}` | `superuser_async` | 删除文件夹（不卸载插件） | Path `folder_name` | `Response[null]` |
| PATCH | `/api/v1/plugin/folders/{folder_name}` | `superuser_async` | 增量更新文件夹展示字段/改名 | Path `folder_name`；Body `PluginFolderUpdateRequest`：`new_name?`、`icon?`、`color?`、`gradient?`、`background?`、`show_icon?` | `Response[null]` |
| PUT | `/api/v1/plugin/folders/{folder_name}/plugins` | `superuser_async` | 条件替换文件夹内插件列表与顺序 | Path `folder_name`；Body `PluginFolderPluginsUpdateRequest`：`plugins: list[str]`、`expected_plugins?: list[str]` | `Response[null]` |
| PUT | `/api/v1/plugin/folders/{folder_name}/plugins/{plugin_id}` | `superuser_async` | 将插件分配（移入）到文件夹 | Path `folder_name`、`plugin_id` | `Response[null]` |
| DELETE | `/api/v1/plugin/folders/{folder_name}/plugins/{plugin_id}` | `superuser_async` | 从文件夹移除单个插件 | Path `folder_name`、`plugin_id` | `Response[null]` |

##### 1.3.3.4 plugininstance（1 个端点，前缀 `/api/v1/plugin`）

职责：按选定范围彻底清理插件实例（不可逆；与“停用”不同，范围必须由调用方逐项给出，未选任何范围直接拒绝）。源码：`plugininstance.py:20-60`。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/plugin/instance/{instance_id}/purge` | `superuser` | 按范围彻底清理插件实例（删配置/插件数据/自有数据库/数据目录） | Path `instance_id`；Body `PluginInstancePurgeRequest`：`config=false`、`plugin_data=false`、`own_database=false`、`data_directory=false`（选 `data_directory` 时自有数据库必然一并销毁） | `Response[PluginInstancePurgeOutcome]`：`purged[]`、`instance_removed`（分身删除、本体保留） |

##### 1.3.3.5 pluginloglevel（3 个端点，前缀 `/api/v1/plugin/loglevel`）

职责：按实例设置/清除插件日志等级覆盖并查询当前有效等级。源码：`pluginloglevel.py:15-84`；模型 `PluginInstanceLogLevelOverview{plugin_id, instances[]}`、`PluginInstanceLogLevel{instance_id, configured_level?, expires_at?, effective_level}`、`PluginInstanceLogLevelUpdateRequest{level, expires_at?}`（`schemas/plugin.py:170-203`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/plugin/loglevel/{plugin_id}` | `superuser` | 查询插件全部实例的日志等级与过期时间 | Path `plugin_id` | `Response[PluginInstanceLogLevelOverview]`：`plugin_id`、`instances[]`（`instance_id`、`configured_level?`、`expires_at?`、`effective_level`） |
| PUT | `/api/v1/plugin/loglevel/{plugin_id}/{instance_id}` | `superuser` | 设置实例日志等级覆盖（立即生效，可带过期时间） | Path `plugin_id`、`instance_id`；Body `PluginInstanceLogLevelUpdateRequest`：`level`、`expires_at?` | `Response[null]`（实例不存在 404） |
| DELETE | `/api/v1/plugin/loglevel/{plugin_id}/{instance_id}` | `superuser` | 清除实例日志等级覆盖，回落全局等级（幂等） | Path `plugin_id`、`instance_id` | `Response[null]`（不存在 404） |

##### 1.3.3.6 plugintarget（3 个端点，前缀 `/api/v1/plugin`）

职责：启用/停用插件实例，设置/清除插件实例默认调用目标。源码：`plugintarget.py:20-105`。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/plugin/instance/{instance_id}/enabled` | `superuser` | 启用/停用插件实例（本体与分身共用；停用保留业务参数与展示信息） | Path `instance_id`；Body `PluginInstanceEnabledRequest`：`enabled: bool` | `Response[null]`（不存在 404） |
| PUT | `/api/v1/plugin/instances/{plugin_id}/{instance_id}/default_target` | `superuser` | 设为插件默认调用目标（自动清除旧默认；并发冲突 409） | Path `plugin_id`、`instance_id` | `Response[null]`（不存在 404） |
| DELETE | `/api/v1/plugin/instances/{plugin_id}/{instance_id}/default_target` | `superuser` | 清除默认调用目标置位（仅当前置位为该实例时动作，幂等） | Path `plugin_id`、`instance_id` | `Response[null]`（不存在 404） |

#### 1.3.4 工作流 workflow（17 个端点）

提供工作流定义、运行状态、执行控制（运行/启用/停用/重置）、动作与事件目录、分享/复用。源码：`app/api/endpoints/workflow.py:54-381`；模型 `app/schemas/workflow.py:17-316`（`Workflow`、`WorkflowUpdate`、`WorkflowShare`、`WorkflowActionDefinition`、`NameValueOption` 等）。全部端点走 `require_web_operation(_async)` 操作权限（`auth.py:280-304`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/workflow/` | `webop("workflow.list")` | 工作流列表（兼容分页，`X-Total-Count`） | 可选分页 `page`/`count` | `Response[list[Workflow]]` |
| GET | `/api/v1/workflow/agent` | `webop("workflow.list")` | Agent 可用工作流精简投影 | Query `state="all"`（W/R/P/S/F/all）、`name?`、`trigger_type="all"`（timer/event/manual/all）、可选分页 | `Response[list[JsonObject]]`：data 为列表（精简字段：`id`、`name`、`description`、`trigger_type`、`state`、`run_count`、`timer`、`event_type`、`add_time`、`last_time`、`current_action`） |
| POST | `/api/v1/workflow/` | `webop("workflow.create")` | 创建工作流 | Body `Workflow`：`name?`、`description?`、`timer?`、`trigger_type="timer"`、`event_type?`、`event_conditions{}`、`actions[]`、`flows[]`、`execution_config{}`（`max_workers?`，允许额外字段） | `Response[null]` |
| GET | `/api/v1/workflow/plugin/actions` | `webop("workflow.plugin.actions")` | 插件声明的工作流动作组 | Query `plugin_id?`（`page`/`count` 存在但未使用） | `Response[list[PluginWorkflowActionGroup]]`：data 为列表，元素含 `plugin_id`、`plugin_name`、`actions[]` |
| GET | `/api/v1/workflow/actions` | `webop("workflow.actions")` | 内置工作流动作定义 | 可选分页 | `Response[list[WorkflowActionDefinition]]` |
| GET | `/api/v1/workflow/event_types` | `webop("workflow.event_types")` | 可用事件类型选项 | 可选分页 | `Response[list[NameValueOption]]`：data 为列表，元素含 `title`、`value` |
| POST | `/api/v1/workflow/share` | `webop("workflow.share")` | 分享工作流到 MoviePilot Server | Body `WorkflowShare`：`id`、`share_title`、`share_comment?`、`share_user`（必填校验） | `Response[null]` |
| DELETE | `/api/v1/workflow/share/{share_id}` | `webop("workflow.share.delete")` | 删除已分享的工作流 | Path `share_id: int` | `Response[null]` |
| POST | `/api/v1/workflow/fork` | `webop("workflow.fork")` | 复用（fork）已分享的工作流 | Body `WorkflowShare`（`id` 为分享 ID） | `Response[null]` |
| GET | `/api/v1/workflow/shares` | `webop("workflow.shares")` | 查询分享的工作流列表 | Query `name?`、`page=1`、`count=30` | `Response[list[WorkflowShare]]`：data 为列表，元素含 `id`、`name`、`description`、`share_title`、`share_comment?`、`share_user`、`share_date?`、`count?` |
| POST | `/api/v1/workflow/{workflow_id}/run` | `webop("workflow.run")` | 立即执行工作流 | Path `workflow_id: int`；Query `from_begin=true` | `Response[null]` |
| POST | `/api/v1/workflow/{workflow_id}/start` | `webop("workflow.start")` | 启用工作流 | Path `workflow_id: int` | `Response[null]` |
| POST | `/api/v1/workflow/{workflow_id}/pause` | `webop("workflow.pause")` | 停用工作流 | Path `workflow_id: int` | `Response[null]` |
| POST | `/api/v1/workflow/{workflow_id}/reset` | `webop("workflow.reset")` | 重置工作流运行状态 | Path `workflow_id: int` | `Response[null]` |
| GET | `/api/v1/workflow/{workflow_id}` | `webop("workflow.get")` | 工作流详情（含运行状态） | Path `workflow_id: int` | `Response[Workflow]`：data 内 `id`、`name`、`description`、`timer`、`trigger_type`、`event_type`、`event_conditions{}`、`actions[]`、`flows[]`、`execution_config{}`、`definition_revision`、`execution_state{started_at?, finished_at?, runtime{progress, finished_actions, running_tasks, errors{}, node_states{}, attempts{}}, nodes{}, outputs{}}`、`add_time`、`last_time` |
| PUT | `/api/v1/workflow/{workflow_id}` | `webop("workflow.update")` | 替换工作流定义（需携带 `expected_definition_revision`，缺失 428，冲突 409） | Path `workflow_id`；Body `WorkflowUpdate`：`name?`、`description?`、`timer?`、`trigger_type?`、`event_type?`、`event_conditions?`、`actions?`、`flows?`、`execution_config?`、`expected_definition_revision`（必填，≥0） | `Response[null]` |
| DELETE | `/api/v1/workflow/{workflow_id}` | `webop("workflow.delete")` | 删除工作流 | Path `workflow_id: int` | `Response[null]` |

#### 1.3.5 过滤规则 rule（14 个端点）

提供过滤规则草稿（自定义规则+规则组联合）读写/检查/保存、内置规则、自定义规则与规则组的增删改查及排序，并在删除规则组时原子清理全局与订阅引用。源码：`app/api/endpoints/rule.py:85-394`；模型 `app/schemas/rule.py:13-256`（`CustomRule`、`FilterRuleGroup`、`RuleDraftRequest`、`RuleDraftCheckRequest`、`RuleDraftSaveRequest`、`RuleDraftState`、`RuleDraftAnalysis`、`RuleDraftFailure`）。写操作均 `superuser_async`；查询走 `require_web_operation_async`。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/rule/draft` | `superuser_async` | 读取完整规则双配置草稿（含版本与诊断） | 无 | `Response[RuleDraftState]`：`revision`、`custom_rules[]`（`rule_id`、`name`、`include?`、`exclude?`、`conflict_groups[]`、`size_range?`、`seeders?`、`publish_time?`、`order`）、`rule_groups[]`（`name`、`rule_string`、`media_type?`、`category?`、`order`）、`diagnostics?`（`RuleDraftAnalysis`） |
| POST | `/api/v1/rule/draft/check` | `superuser_async` | 联合检查完整规则草稿并可选模拟组叠加 | Body `RuleDraftCheckRequest`：`revision`（≥1）、`custom_rules[]`（≤1000）、`rule_groups[]`（≤1000）、`check_groups[]`（≤1000） | `Response[RuleDraftAnalysis]`：`revision`、`fingerprint`、`conflicts[]`、`warnings[]`、`unknowns[]`、`complete` |
| POST | `/api/v1/rule/draft/save` | `superuser_async` | 独立保存一类规则定义（版本 CAS；冲突返回 `RuleDraftFailure`） | Body `RuleDraftSaveRequest`：`revision`（≥1）、`custom_rules?` 或 `rule_groups?`（二选一） | `Response[RuleDraftState]`；失败 `data=RuleDraftFailure`（`code: rule_conflicts\|revision_conflict\|invalid_draft`、`expected_revision?`、`actual_revision?`、`diagnostics?`） |
| GET | `/api/v1/rule/builtin` | `webop("filter.builtin")` | 查询内置过滤规则及规则串语法 | Query `rule_ids[]?`（可重复，省略=全部） | `Response[JsonObject]` |
| GET | `/api/v1/rule/custom` | `webop("filter.custom")` | 查询自定义过滤规则及可选组引用 | Query `rule_ids[]?`（可重复）、`include_group_refs=true` | `Response[JsonObject]` |
| GET | `/api/v1/rule/groups` | `webop("filter.groups")` | 查询规则组及可选使用情况 | Query `group_names[]?`（可重复）、`include_usage?`（默认见源码 `rule.py:213-227`） | `Response[JsonObject]` |
| POST | `/api/v1/rule/custom` | `superuser_async` | 新增自定义过滤规则 | Body `CustomFilterRuleCreateRequest`：`rule_id`、`name`、`include?`、`exclude?`、`conflict_groups[]`、`size_range?`、`seeders?`、`publish_time?` | `Response[JsonObject]` |
| PUT | `/api/v1/rule/custom/reorder` | `superuser_async` | 调整自定义规则顺序（可带预期顺序防并发） | Body `CustomFilterRuleReorderRequest`：`rule_ids[]`、`expected_rule_ids?` | `Response[JsonObject]` |
| PUT | `/api/v1/rule/custom/{rule_id}` | `superuser_async` | 更新自定义规则（可改 ID） | Path `rule_id`；Body `CustomFilterRuleUpdateRequest`：`new_rule_id?`、`name?`、`include?`、`exclude?`、`size_range?`、`seeders?`、`publish_time?`、`conflict_groups?` | `Response[JsonObject]` |
| DELETE | `/api/v1/rule/custom/{rule_id}` | `superuser_async` | 删除自定义规则 | Path `rule_id` | `Response[JsonObject]` |
| POST | `/api/v1/rule/groups` | `superuser_async` | 新增过滤规则组 | Body `FilterRuleGroupCreateRequest`：`name`（≤256）、`rule_string`（≤65536）、`media_type?`、`category?` | `Response[JsonObject]` |
| PUT | `/api/v1/rule/groups/reorder` | `superuser_async` | 调整规则组顺序（可带预期顺序防并发） | Body `FilterRuleGroupReorderRequest`：`group_names[]`、`expected_group_names?` | `Response[JsonObject]` |
| PUT | `/api/v1/rule/groups/{name:path}` | `superuser_async` | 更新规则组（名称可含 `/`） | Path `name`；Body `FilterRuleGroupUpdateRequest`：`new_name?`、`rule_string?`、`media_type?`、`category?` | `Response[JsonObject]` |
| DELETE | `/api/v1/rule/groups/{name:path}` | `superuser_async` | 删除规则组并原子清理全局与订阅引用 | Path `name` | `Response[JsonObject]` |

#### 1.3.6 推荐 recommend（17 个端点）

提供推荐数据源事件聚合、Agent 统一推荐结果，以及 Bangumi 日历、音乐榜单/豆瓣音乐、豆瓣影视榜单与 TMDB 榜单/趋势。源码：`app/api/endpoints/recommend.py:282-625`；模型 `app/schemas/recommend.py:8-60`（`AgentRecommendationItem`）、`app/schemas/context.py`（`MediaInfo`）。`/agent` 使用 `recommendation.list`，其余推荐端点以 `recommendation.browse` 为主（`/source` 额外接受 `workflow.actions`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/recommend/source` | `op("recommendation.browse", "workflow.actions")` | 获取推荐数据源（事件聚合的 `extra_sources`） | 可选分页 | `Response[list[MediaInfo]]`：data 为列表（推荐源条目，按 `media_enabled` 过滤） |
| GET | `/api/v1/recommend/agent` | `op("recommendation.list")` | 统一获取 Agent 推荐结果（影视/动画/音乐有界投影） | Query `source="tmdb_trending"`、`media_type="all"`、`page=1`、`music_type?`、`range_name="this_month"`、`sort_by="listen_count.desc"`、`days=14`、`fresh_sort="release_date"`、`past=true`、`future=true`、`min_listen_count=0`、`with_cover=false`；无 `count` 参数（服务端固定 20 条，`recommend.py:327`） | `Response[list[AgentRecommendationItem]]`：`title?`、`en_title?`、`year?`、`type?`、`season?`、`tmdb_id?`、`imdb_id?`、`douban_id?`、`bangumi_id?`、`anilist_id?`、`media_source?`、`media_id?`、`poster_path?`、`overview?`、`vote_average?` 等 |
| GET | `/api/v1/recommend/bangumi_calendar` | `op("recommendation.browse")` | Bangumi 每日放送日历 | Query `page=1`、`count=30`（分页实际生效） | `Response[list[MediaInfo]]`：data 为列表（按周分组/日历条目） |
| GET | `/api/v1/recommend/music_weekly` | `op("recommendation.browse")` | 音乐周榜 | Query `page=1`、`count=30`（音源固定 ListenBrainz，无 `media_source` 参数） | `Response[list[MusicInfo]]`：data 为列表（简化投影） |
| GET | `/api/v1/recommend/music_douban` | `op("recommendation.browse")` | 豆瓣音乐榜单（固定标签/排序） | Query `page=1`、`count=30`（排序由服务端固定，无 `sort` 参数） | `Response[list[MusicInfo]]`：data 为列表（简化投影） |
| GET | `/api/v1/recommend/douban_showing` | `op("recommendation.browse")` | 豆瓣正在上映 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_movies` | `op("recommendation.browse")` | 豆瓣电影分类列表 | Query `sort="R"`、`tags=""`、`page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_tvs` | `op("recommendation.browse")` | 豆瓣剧集分类列表 | Query `sort="R"`、`tags=""`、`page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_movie_top250` | `op("recommendation.browse")` | 豆瓣电影 Top250 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_tv_weekly_chinese` | `op("recommendation.browse")` | 豆瓣华语口碑剧集周榜 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_tv_weekly_global` | `op("recommendation.browse")` | 豆瓣全球口碑剧集周榜 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_tv_animation` | `op("recommendation.browse")` | 豆瓣动画剧集榜 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_movie_hot` | `op("recommendation.browse")` | 豆瓣热门电影 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/douban_tv_hot` | `op("recommendation.browse")` | 豆瓣热门剧集 | Query `page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/tmdb_movies` | `op("recommendation.browse")` | TMDB 电影发现 | Query `sort_by="popularity.desc"`、`with_genres=""`、`with_original_language=""`、`with_keywords=""`、`with_watch_providers=""`、`vote_average=0.0`、`vote_count=0`、`release_date=""`、`page=1` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/tmdb_tvs` | `op("recommendation.browse")` | TMDB 剧集发现 | Query 同上（`sort_by`、`with_genres`、`with_original_language`、`with_keywords`、`with_watch_providers`、`vote_average`、`vote_count`、`release_date`、`page`） | `Response[list[MediaInfo]]` |
| GET | `/api/v1/recommend/tmdb_trending` | `op("recommendation.browse")` | TMDB 流行趋势 | Query `page=1` | `Response[list[MediaInfo]]` |

#### 1.3.7 通知 notification（16 个端点）

提供共享通知渠道连接（创建/编辑/凭据核验轮换/删除/引用计数）、通知投递路由与机器人交互策略的版本化配置、AppPush/鸿蒙 App 设备通知自助管理、旧版渠道配置兼容保存及统一管理透传。源码：`app/api/endpoints/notification.py:88-373`；模型 `app/schemas/channel.py:35-485`（`ChannelSettingsView`、`ChannelConnectionInfo`、`ChannelConnectionCreate`、`ChannelConnectionEdit`、`ChannelConnectionForm`、`ChannelConnectionDelete`、`ChannelCredentialRotation`、`ChannelCardOrder`、`NotificationRoute`、`NotificationRouteEdit`、`InteractionPolicy`、`InteractionPolicyEdit`、`ChannelConnectionReferences`、`NotificationRuleAccount`）、`app/schemas/push.py:11-60`、`app/schemas/common.py:96-106`。除 App 设备自助接口用 `get_current_active_user` 外，均为超管；写操作按 `expected_revision` 做乐观并发（冲突 409）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/notification/channels` | `superuser` | 读取通知与机器人交互的版本化设置总览 | 无 | `Response[ChannelSettingsView]`：`connections[]`（`id`、`name`、`provider`、`mode`、`identity_namespace`、`enabled`、`revision`、`credential_status`、`inbound_token_configured`、`can_rotate_credential`）、`notifications[]`（`NotificationRoute`）、`interactions[]`（`InteractionPolicy`）、`notification_target_kinds{}`、`admission_modes{}`、`interaction_scopes[]`、`rule_kinds{}`、`orders{}`、`providers{}`、`capabilities{}`、`can_edit_provider_config`、`can_delete_connections` |
| GET | `/api/v1/notification/channels/notification-accounts` | `superuser_async` | 读取投递规则可选的本地账号及通知身份 | 可选分页 | `Response[list[NotificationRuleAccount]]`：`name`、`identity` |
| POST | `/api/v1/notification/channels/connections` | `superuser` | 创建共享渠道连接（新独立身份，私有配置不回显） | Body `ChannelConnectionCreate`（`extra="forbid"`）：`name`、`provider`、`provider_config: dict[str, JsonData]` | `Response[ChannelConnectionInfo]` |
| GET | `/api/v1/notification/channels/{connection_id}/connection` | `superuser` | 读取连接可编辑表单（机密字段脱敏并标记已配置） | Path `connection_id: str` | `Response[ChannelConnectionForm]`：`revision`、`values{}`、`editable_fields[]`、`configured_fields[]`；不存在 404 |
| PUT | `/api/v1/notification/channels/order/{feature}` | `superuser` | 保存当前设置页的渠道卡片顺序（按读取顺序校验冲突） | Path `feature: ChannelFeature`；Body `ChannelCardOrder`：`expected_order[]`、`order[]` | `Response[tuple[str, ...]]`（保存后的顺序） |
| PUT | `/api/v1/notification/channels/{connection_id}/connection` | `superuser` | 更新连接名称、总开关与平台配置 | Path `connection_id`；Body `ChannelConnectionEdit`：`name`、`enabled`、`provider_config?`（省略保留原字段与凭据）、`inbound_token?`（32..256）、`expected_revision` | `Response[ChannelConnectionInfo]` |
| PUT | `/api/v1/notification/channels/{connection_id}/credential` | `superuser` | 核验并轮换连接凭据（同身份保留原授权与目标；待核验时 `success=false` 但返回 data） | Path `connection_id`；Body `ChannelCredentialRotation`：`secret`（1..512，仅写入）、`expected_revision` | `Response[ChannelConnectionInfo]` |
| GET | `/api/v1/notification/channels/{connection_id}/references` | `superuser` | 读取连接关联的成员与任务数量（用于删除确认） | Path `connection_id` | `Response[ChannelConnectionReferences]`：`member_count`、`task_count`；不存在 404、授权服务不可用 503 |
| DELETE | `/api/v1/notification/channels/{connection_id}/connection` | `superuser` | 删除共享连接（核对连接/通知/交互三资源版本，终止收发并保留历史引用） | Path `connection_id`；Body `ChannelConnectionDelete`：`expected_revision`、`notification_revision?`、`interaction_revision?` | `Response[ChannelConnectionInfo]` |
| PUT | `/api/v1/notification/channels/{connection_id}/notification` | `superuser` | 保存该连接的事件投递设置 | Path `connection_id`；Body `NotificationRouteEdit`：`enabled`、`message_types?`、`rules?`（≤100）、`expected_revision` | `Response[NotificationRoute]`：`connection_id`、`identity_namespace`、`enabled`、`message_types[]`、`rules?`、`revision` |
| PUT | `/api/v1/notification/channels/{connection_id}/interaction` | `superuser` | 保存该连接的机器人交互策略 | Path `connection_id`；Body `InteractionPolicyEdit`（`extra="allow"`）：`enabled`、`platform_options?`、`admission?`（manual/manual_rules/rules/open）、`allow_public_agent?`、`admission_rules?`（≤100）、`auto_download?`、`auto_download_rules?`（≤100）、`expected_revision` | `Response[InteractionPolicy]` |
| POST | `/api/v1/notification/app/instance` | `superuser` | 轮换整个实例的 AppPush 发送凭据（不返回密钥） | Body `AppPushInstanceRequest`（`extra="forbid"`）：`action="rotate"`、`source`（已保存且启用的 AppPush 渠道名） | `Response[dict]`（渠道模块结果：`success`/`message`/`data`） |
| POST | `/api/v1/notification/app` | `verify_token`（`get_current_active_user`） | 管理当前用户的 App 通知设备（归属强制注入，不能操作他人设备） | Body `AppPushRequest`（`extra="forbid"`）：`action`（status/register/unregister/pair/test）、`installation`（16..64）、`origin`、`token?`（APNs，仅注册）、`topic?`、`environment="sandbox"`、`source?` | `Response[dict]` |
| POST | `/api/v1/notification/app/harmony` | `verify_token`（`get_current_active_user`） | 管理当前用户的鸿蒙通知设备 | Body `HarmonyAppPushRequest`（`extra="forbid"`）：`action`（status/register/unregister/test）、`installation`（32 位 hex）、`origin`、`token?`（Push Kit）、`topic?` | `Response[dict]` |
| POST | `/api/v1/notification/config` | `superuser` | 保存兼容（旧版）通知渠道配置列表（规整身份/名称，冲突 409） | Body `list[NotificationConf]`（`Body(...)`） | `Response[dict]`：`data.value`（当前配置），失败 `success=false` |
| POST | `/api/v1/notification/manage` | `superuser` | 通知渠道统一管理透传入口（渠道标识/动作/表单参数由前端上送） | Body `ManageRequest`：`target`、`action`、`params{}` | `Response[dict]`（`success`/`message`/`data` 来自 `NotificationChain().manage_channel`） |

#### 1.3.8 消息与回调 message / webhook（13 个端点）

提供消息历史与通知中心、Web 消息入口、微信等外部回调验签与接收、浏览器 Web Push 订阅管理；`webhook` 提供通用外部 Webhook 回调入口。源码：`app/api/endpoints/message.py:154-546`（11）、`webhook.py:27-57`（2）；模型 `app/schemas/message.py:25-96,761-833`、`app/schemas/push.py`。`verify_apitoken` 仅认实例 `API_TOKEN`（`X-API-KEY` 头或 `?token=` 兼容查询参数）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| POST | `/api/v1/message/` | `verify_apitoken` | 接收外部用户消息并交给消息链处理（兼容 JSON/form/查询参数） | 原始 body/form/Query args（如 `source`）；Header `X-MoviePilot-Channel-Token?`（注入 `channel_token`） | `Response[null]` |
| POST | `/api/v1/message/web` | `verify_token`（`get_current_active_user`） | 接收当前登录用户的 Web 消息（按真实登录身份绑定权限） | Query/Form `text?`；JSON body 可含 `text`、`image?`、`images?` | `Response[null]` |
| GET | `/api/v1/message/web` | `verify_token` | 获取消息历史（兼容旧路径，已 `deprecated=True`） | Query `page=1`（≥1）、`count=20`（≥1） | `Response[list[MessageHistoryItem]]`：data 为列表，元素含 `id`、`channel`、`source`、`mtype`、`title`、`text`、`image`、`poster`、`link`、`userid`、`reg_time`、`action`（0 接收/1 发送）、`note` |
| GET | `/api/v1/message/history` | `verify_token` | 分页获取消息历史（接收+发送，按查看者权限过滤） | Query `page=1`、`count=20` | `Response[list[MessageHistoryItem]]` |
| GET | `/api/v1/message/notification` | `verify_token` | 分页获取清理水位之后的系统通知（仅发送方向） | Query `page=1`、`count=20` | `Response[list[MessageHistoryItem]]` |
| DELETE | `/api/v1/message/notification` | `superuser` | 按范围记录通知中心清理时间（后续查询服务端过滤） | Query `scope="all"`（all/system/media） | `Response[MessageClearData]`：`clear_before{all, system, media}`（毫秒时间戳） |
| GET | `/api/v1/message/` | `verify_apitoken` | 外部渠道回调验签（微信 `echostr` 等，验签通过返回纯文本） | Query `echostr`、`msg_signature`、`timestamp`、`nonce`、`source?` | `response_model=None`（不经统一壳）：微信验签成功返回 `PlainTextResponse`（echostr 原文），失败返回文本提示；VoceChat 返回 JSON `{"status":"OK"}`（`message.py:325-415`） |
| GET | `/api/v1/message/webpush/public-key` | `verify_token` | 获取浏览器 Web Push VAPID 公钥 | 无 | `Response[WebPushPublicKeyData]`：`public_key`（base64url 未压缩 P-256） |
| POST | `/api/v1/message/webpush/subscribe` | `verify_token`（`get_current_active_user`） | 保存当前用户的 Web Push 订阅 | Body `Subscription`：`endpoint?`、`keys?{}` | `Response[null]` |
| POST | `/api/v1/message/webpush/unsubscribe` | `verify_token`（`get_current_active_user`） | 删除当前用户的 Web Push 订阅 | Body `Subscription`：`endpoint?`、`keys?{}` | `Response[null]` |
| POST | `/api/v1/message/webpush/send` | `superuser` | 向全部已订阅浏览器设备发送 Web Push 测试通知 | Body `SubscriptionMessage`：`title?`、`body?`、`icon?`、`url?`、`data?{}` | `Response[null]`（`message` 含成功/失败设备数） |
| POST | `/api/v1/webhook/` | `verify_apitoken` | 通用 Webhook 回调入口（POST 体/表单/查询参数交给 `WebhookChain` 后台任务） | 原始 body/form/Query args（配置需带 `token=API_TOKEN&source=媒体服务器名`） | `Response[null]` |
| GET | `/api/v1/webhook/` | `verify_apitoken` | 通用 Webhook 回调入口（GET 兼容） | 原始 Query args（`token`、`source` 等） | `Response[null]` |

#### 1.3.9 弹幕 danmaku（11 个端点）

提供自定义弹弹play 兼容弹幕代理：状态与管理员配置（上游地址/鉴权方式/缓存策略）、上游连通性测试、自动匹配/手动绑定/搜索/作品与弹幕拉取（含 gzip、ETag 条件请求）、缓存清理。源码：`app/api/endpoints/danmaku.py:36-403`；模型 `app/schemas/danmaku.py:37-265`。`/comments/{episode_id}` 直接透传上游响应体（`response_class=Response`、`response_model=None`，原生响应不经统一壳）；其余端点均由 `ResponseAPIRouter` 包装为 `Response[...]`。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/danmaku/status` | `verify_token` | 查询弹幕代理是否启用及缓存统计 | 无 | `Response[DanmakuStatusResponse]`：`enabled`、`cache_stats{cache_stats: DanmakuCacheStats{file_count, total_bytes, max_mb}}` |
| GET | `/api/v1/danmaku/config` | `superuser` | 读取弹幕代理配置（密钥只返回是否已保存） | 无 | `Response[DanmakuConfigResponse]`：`enabled`、`api_base_url`、`auth_mode`（none/dandanplay_v2/header_token）、`app_id`、`has_app_secret`、`token_header`、`token_prefix`、`has_token`、`with_related`、`ch_convert`、`cache_ttl_hours`、`cache_max_mb`、`timeout_seconds`、`use_proxy`、`verify_tls` |
| PUT | `/api/v1/danmaku/config` | `superuser` | 保存弹幕代理配置（可显式清除已存密钥/令牌） | Body `DanmakuConfigUpdateRequest`：`enabled`、`api_base_url`、`auth_mode`、`app_id`、`app_secret?`、`clear_app_secret=false`、`token_header`、`token_prefix`、`token?`、`clear_token=false`、`with_related`、`ch_convert`（0..2）、`cache_ttl_hours`（1..720）、`cache_max_mb`（16..10240）、`timeout_seconds`（2..60）、`use_proxy`、`verify_tls` | `Response[DanmakuConfigResponse]` |
| POST | `/api/v1/danmaku/config/test` | `superuser` | 测试弹幕上游连通性与鉴权（可用未保存表单覆盖项） | Body `DanmakuConfigTestRequest?`：`api_base_url?`、`auth_mode?`、`app_id?`、`app_secret?`、`token_header?`、`token_prefix?`、`token?`、`timeout_seconds?`、`use_proxy?`、`verify_tls?` | `Response[DanmakuConfigTestResult]`：`ok`、`latency_ms`、`status_code?`、`message`（脱敏） |
| POST | `/api/v1/danmaku/match` | `verify_token` | 匹配当前播放媒体的弹幕分集（绑定 > L1 缓存 > 自动匹配 > 剧名兜底） | Body `DanmakuMatchRequest`：`item_id?`、`server?`、`title?`、`series_name?`、`season_number?`、`episode_number?`、`year?`、`tmdb_id?`、`file_name?`、`file_size?`、`duration_ms?` | `Response[DanmakuMatchResponse]`：`matched`、`from_binding`、`shift_ms`、`episode?`（`episode_id`、`anime_id?`、`anime_title`、`episode_title`、`episode_number?`、`anime_type?`、`shift_ms`）、`candidates[]` |
| GET | `/api/v1/danmaku/search` | `verify_token` | 按关键词搜索上游弹幕作品/分集 | Query `keyword`（1..120，必填）、`episode?`（≤32）、`type?`（alias `type`，≤32） | `Response[list[DanmakuAnimeSearchItem]]`：`anime_id`、`anime_title`、`anime_type?`、`episode_count?`、`episodes[]` |
| GET | `/api/v1/danmaku/bangumi/{anime_id}` | `verify_token` | 查询弹幕作品详情与分集列表 | Path `anime_id: int` | `Response[DanmakuBangumiResponse]`（作品信息 + `episodes[]`） |
| GET | `/api/v1/danmaku/comments/{episode_id}` | `verify_token` | 拉取指定分集弹幕（gzip/ETag 缓存与简繁转换） | Path `episode_id: int`；Query `ch_convert?`（0..2）、`force_refresh=false`；Header `If-None-Match?`、`Accept-Encoding?` | 原生 `Response` 透传上游弹幕响应体（`response_class=Response`、`response_model=None`，不经统一壳；条件命中 304） |
| PUT | `/api/v1/danmaku/bindings` | `verify_token` | 保存手动纠偏绑定（媒体条目→弹幕分集） | Body `DanmakuBindingRequest`：`server?`、`item_id?`、`tmdb_id?`、`season_number?`、`episode_number?`、`episode_id`、`anime_id?`、`anime_title=""`、`episode_title=""`、`shift_ms=0`（-600000..600000） | `Response[DanmakuEpisodeCandidate]` |
| DELETE | `/api/v1/danmaku/bindings` | `verify_token` | 删除手动纠偏绑定 | Query `server?`（≤128）、`item_id?`（≤256）、`tmdb_id?`（≤64）、`season_number?`、`episode_number?` | `Response[bool]` |
| DELETE | `/api/v1/danmaku/cache` | `superuser` | 清空 L1 匹配缓存与 L2 磁盘弹幕文件 | 无 | `Response[DanmakuCacheClearResult]`：`removed_files`、`freed_bytes` |

#### 1.3.10 小组件 widget（7 个端点）

提供移动端/桌面小组件的受限只读快照与本用户授权管理：账户上下文、登记/轮换专用 Bearer 凭据、撤销（本机或自身凭据）、总览快照、插件小组件目录与单插件快照。源码：`app/api/endpoints/widget.py:36-217`；模型 `app/schemas/widget.py:22-217`（`WidgetContext`、`WidgetRegistrationRequest/Response`、`WidgetSnapshot`、`PluginWidgetCatalog`、`PluginWidgetSnapshot`）；鉴权 `app/api/dependencies/widget.py`（`get_widget_grant` 仅接受 `Authorization: Bearer` 小组件专用凭据，返回前复核撤销、到期与最新管理员权限）。三个只读快照/目录端点（`/snapshot`、`/plugins`、`/plugins/{plugin_id}`）显式 `openapi_extra={RAW_RESPONSE_OPENAPI_KEY: True}` 强制 raw，返回裸模型（`response_model_exclude_none=True`，带 `WIDGET_CACHE_HEADERS`）；其余端点走统一壳 `Response[...]`。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/widget/context` | `verify_token`（`get_current_active_user`） | 读取当前登录用户的小组件账户上下文 | 无 | `Response[WidgetContext]`：`version=1`、`owner`（32 位 hex）、`availableContents[]`（≤6，按最新权限） |
| POST | `/api/v1/widget/registrations` | `verify_token`（`get_current_active_user`） | 启用或轮换本机小组件授权（同用户+安装原子轮换，旧凭据失效） | Body `WidgetRegistrationRequest`：`installationId: UUID` | `Response[WidgetRegistrationResponse]`：`version=1`、`registrationId`（UUID）、`installationId`、`owner`、`secret`（仅本次，Bearer）、`expiresAt`（UTC Unix 秒）、`availableContents[]` |
| DELETE | `/api/v1/widget/registrations/{registration_id}` | `verify_token`（`get_current_active_user`） | 移除本用户的指定小组件授权 | Path `registration_id: UUID` | `Response[null]` |
| DELETE | `/api/v1/widget/registration` | `widget_grant` | 用小组件凭据撤销自身授权 | 无（凭据来自 `Authorization: Bearer`） | `Response[null]` |
| GET | `/api/v1/widget/snapshot` | `widget_grant` | 读取小组件只读总览快照（≤32 KiB；权限变化即重新鉴权） | 无 | 裸 `WidgetSnapshot`（`openapi_extra` 强制 raw，不经统一壳）：`version=1`、`owner`、`generatedAt`、`expiresAt`、`availableContents[]`、`sections[]`（各来源独立结果与指标） |
| GET | `/api/v1/widget/plugins` | `widget_grant` | 读取可绑定的插件小组件目录 | 无 | 裸 `PluginWidgetCatalog`（`openapi_extra` 强制 raw，不经统一壳）：`version=1`、`owner`、`generatedAt`、`expiresAt`、`widgets[]`（`PluginWidgetDescriptor`，≤64） |
| GET | `/api/v1/widget/plugins/{plugin_id}` | `widget_grant` | 读取单个插件小组件只读快照（≤32 KiB） | Path `plugin_id: str`；Query `key=""`（插件内小组件子键） | 裸 `PluginWidgetSnapshot`（`openapi_extra` 强制 raw，不经统一壳）：`version=1`、`owner`、`generatedAt`、`expiresAt`、`pluginId`、`pluginName`、`widgetKey`、`state`（ready/empty/unavailable）、`updatedAt?`、`kind`、`title`、`subtitle?`、`metrics[]`（≤8）、`items[]`（≤6） |

#### 1.3.11 年度报告 annualreport（1 个端点）

提供 MoviePilot 年度报告完整载荷（严格脱敏白名单，不含站点名、路径与种子原名）。源码：`app/api/endpoints/annualreport.py:20-44`；模型 `app/schemas/annualreport.py:250-300`（`AnnualReportData`）；前缀 `/annual-report`（`routers.py:96`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/annual-report` | `superuser_async` | 生成并返回指定年份年度报告 | Query `year: int` | `Response[AnnualReportData]`：`year`、`is_final`、`period_label`、`generated_at`、`campaign{}`、`companion?`、`overview{}`、`night_guard{}`、`taste{}`、`ecosystem{}`、`verdict{}` |

#### 1.3.12 GitHub 授权 github（11 个端点）

提供 GitHub Token 设备流授权/状态/手动令牌/清除，社区勋章档案，以及仅首次初始化窗口可用的专用授权子路由（`initialization_router` 挂 `/login/github-auth`，`routers.py:97`）。源码：`app/api/endpoints/github.py:40-306`；模型 `app/schemas/github.py:10-105`（`GithubCommunityProfile`、`GithubTokenStatus`、`GithubDeviceAuthStart`、`GithubDeviceAuthPollRequest`、`GithubDeviceAuthPoll`、`GithubManualTokenRequest`）。主路由均 `superuser_async`；初始化子路由依赖 `get_user_service` 并在处理前校验“首次初始化窗口仍开放”（`_ensure_initialization_open`，`github.py:76-82`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/github/community` | `superuser_async` | 查询 GitHub 社区勋章档案 | 无 | `Response[GithubCommunityProfile]`：`state`（disabled/unconfigured/ready/unavailable）、`login?`、`user_id?`、`medals[]`、`generated_at?`、`checked_at?`、`stale`、`refreshing` |
| GET | `/api/v1/github/auth/status` | `superuser_async` | 查询 GitHub Token 配置与校验状态 | 无 | `Response[GithubTokenStatus]`：`configured`、`valid?`、`source?`（oauth/manual）、`login?`、`masked_token?`、`expires_at?`、`needs_reauthorization` 等 |
| POST | `/api/v1/github/auth/start` | `superuser_async` | 发起 GitHub 设备流授权 | 无 | `Response[GithubDeviceAuthStart]`：`session_id`、`verification_uri`、`user_code`、`expires_in`、`interval_seconds` |
| POST | `/api/v1/github/auth/poll` | `superuser_async` | 轮询设备流授权结果 | Body `GithubDeviceAuthPollRequest`：`session_id`（1..128） | `Response[GithubDeviceAuthPoll]`：`state`（pending/authorized/slow_down/denied/expired/failed）、`message`、`retry_after?`、`status?`（`GithubTokenStatus`） |
| POST | `/api/v1/github/auth/manual` | `superuser_async` | 手动保存 GitHub 访问令牌 | Body `GithubManualTokenRequest`：`token`（1..512） | `Response[GithubTokenStatus]` |
| DELETE | `/api/v1/github/auth/token` | `superuser_async` | 清除已保存的 GitHub Token | 无 | `Response[null]` |
| GET | `/api/v1/login/github-auth/status` | 无 Depends（初始化窗口校验，`get_user_service`） | 首次初始化专用：查询 GitHub 授权状态 | 无 | `Response[GithubTokenStatus]` |
| POST | `/api/v1/login/github-auth/start` | 无 Depends（初始化窗口校验） | 首次初始化专用：发起设备流授权 | 无 | `Response[GithubDeviceAuthStart]` |
| POST | `/api/v1/login/github-auth/poll` | 无 Depends（初始化窗口校验） | 首次初始化专用：轮询授权结果 | Body `GithubDeviceAuthPollRequest`：`session_id` | `Response[GithubDeviceAuthPoll]` |
| POST | `/api/v1/login/github-auth/manual` | 无 Depends（初始化窗口校验） | 首次初始化专用：手动保存 Token | Body `GithubManualTokenRequest`：`token` | `Response[GithubTokenStatus]` |
| DELETE | `/api/v1/login/github-auth/token` | 无 Depends（初始化窗口校验） | 首次初始化专用：清除 Token | 无 | `Response[None]` |

### 1.4 其余功能域

> 本节的三个模块属于媒体元数据/探索查询域（Bangumi、AniList、探索发现），端点均以 `verify_token` 鉴权，经 `ResponseAPIRouter` 统一包装为 `Response[MediaInfo]` / `Response[list[MediaInfo]]` / `Response[MediaPerson]`（字段位于 `data` 内）。`MediaInfo` 为宿主统一媒体信息模型（`app/schemas/context.py`），关键字段：`type`、`title`、`en_title`、`year`、`season`、`episode`、`tmdb_id`、`imdb_id`、`tvdb_id`、`douban_id`、`bangumi_id`、`anilist_id`、`media_source`、`media_id`、`overview`、`poster_path`、`backdrop_path`、`vote_average`、`genres[]`、`status`、`runtime` 等；`MediaPerson` 为演职员/人物信息（`id`、`name`、`original_name`、`profile_path`、`character`、`job`、`department` 等，详见 `app/schemas/context.py`）。

#### 1.4.1 Bangumi bangumi（5 个端点）

提供 Bangumi 条目搜索/发现、详情、演职员表、推荐与人物详情/人物作品查询。源码：`app/api/endpoints/bangumi.py:20-115`；模型 `app/schemas/context.py`（`MediaInfo`、`MediaPerson`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/bangumi/credits/{bangumiid}` | `verify_token` | 查询 Bangumi 演职员表（分页切片） | Path `bangumiid: int`；Query `page=1`、`count=20` | `Response[list[MediaPerson]]` |
| GET | `/api/v1/bangumi/recommend/{bangumiid}` | `verify_token` | 查询 Bangumi 相关推荐 | Path `bangumiid: int`；Query `page=1`、`count=20` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/bangumi/person/{person_id}` | `verify_token` | 查询 Bangumi 人物详情 | Path `person_id: int` | `Response[MediaPerson]` |
| GET | `/api/v1/bangumi/person/credits/{person_id}` | `verify_token` | 查询 Bangumi 人物参与作品 | Path `person_id: int`；Query `page=1`、`count=20` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/bangumi/{bangumiid}` | `verify_token` | 查询 Bangumi 条目详情 | Path `bangumiid: int` | `Response[MediaInfo]` |

#### 1.4.2 AniList anilist（8 个端点）

提供 AniList 动画趋势、本季热门、条件发现、详情、演职员表、推荐以及人物详情/人物作品查询。源码：`app/api/endpoints/anilist.py:19-192`；模型 `app/schemas/context.py`；分页参数约束 `page`（≥1）、`count`（1..50）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/anilist/trending` | `verify_token` | AniList 热门趋势 | Query `page`（≥1）、`count`（1..50） | `Response[list[MediaInfo]]` |
| GET | `/api/v1/anilist/popular-this-season` | `verify_token` | AniList 本季热门 | Query `page`、`count` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/anilist/discover` | `verify_token` | AniList 条件发现 | Query `search?`、`genre?`、`format?`（alias `format`）、`season?`、`season_year?`、`status?`、`country?`、`sort?`、`page`、`count` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/anilist/credits/{anilist_id}` | `verify_token` | AniList 演职员表 | Path `anilist_id: int`；Query `page`、`count` | `Response[list[MediaPerson]]` |
| GET | `/api/v1/anilist/recommend/{anilist_id}` | `verify_token` | AniList 相关推荐 | Path `anilist_id: int`；Query `page`、`count` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/anilist/person/{person_id}` | `verify_token` | AniList 人物详情 | Path `person_id: int` | `Response[MediaPerson]` |
| GET | `/api/v1/anilist/person/credits/{person_id}` | `verify_token` | AniList 人物参与作品 | Path `person_id: int`；Query `page`、`count` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/anilist/{anilist_id}` | `verify_token` | AniList 动画详情（未找到返回空 `MediaInfo`） | Path `anilist_id: int` | `Response[MediaInfo]` |

#### 1.4.3 探索 discover（6 个端点）

提供探索数据源事件聚合，以及 Bangumi/豆瓣/TMDB 的探索列表。源码：`app/api/endpoints/discover.py:31-168`；模型 `app/schemas/context.py`、`app/schemas/search.py`（`DiscoverMediaSource`）。

| 方法 | 完整路径（含 /api/v1 前缀） | 鉴权依赖 | 摘要 | 关键请求字段 | 关键响应字段 |
|---|---|---|---|---|---|
| GET | `/api/v1/discover/source` | `verify_token` | 获取探索数据源（事件聚合 `extra_sources`） | 可选分页 | `Response[list[DiscoverMediaSource]]` |
| GET | `/api/v1/discover/bangumi` | `verify_token` | 探索 Bangumi 条目 | Query `type=2`、`cat?`、`sort="rank"`、`year?`、`page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/discover/douban_movies` | `verify_token` | 探索豆瓣电影 | Query `sort="R"`、`tags=""`、`page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/discover/douban_tvs` | `verify_token` | 探索豆瓣剧集 | Query `sort="R"`、`tags=""`、`page=1`、`count=30` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/discover/tmdb_movies` | `verify_token` | 探索 TMDB 电影 | Query `sort_by="popularity.desc"`、`with_genres=""`、`with_original_language=""`、`with_keywords=""`、`with_watch_providers=""`、`vote_average=0.0`、`vote_count=0`、`release_date=""`、`page=1` | `Response[list[MediaInfo]]` |
| GET | `/api/v1/discover/tmdb_tvs` | `verify_token` | 探索 TMDB 剧集 | Query 同上（`sort_by`、`with_genres`、`with_original_language`、`with_keywords`、`with_watch_providers`、`vote_average`、`vote_count`、`release_date`、`page`） | `Response[list[MediaInfo]]` |

---

### 1.5 其余域端点计数与自查

**计数方法**：对 26 个端点模块做 AST 静态扫描（`app/api/endpoints/<module>.py` 中所有 `router` / `audit_router` / `initialization_router` 上的 `get/post/put/delete/patch/websocket/api_route` 装饰器，逐函数逐个装饰器计数；同一函数挂两个路径装饰器时计 2 个，如 `message.py:238-249` 的 `GET /web` 与 `GET /history`）。再用 `routers.py:75-122` 的 `RouterSpec` 前缀与 `plugin.py:101` 的 `routes.extend` 还原完整路径。未发现 `add_api_route` 动态注册端点（全量 grep `add_api_route` 于 `app/api/endpoints` 无命中）。`identifier` 与 `module` 归 1.1 节，未计入本部分。

**分域计数（与各节表格行数一致）**

| 小节 | 模块 | 端点数 |
|---|---|---|
| 1.3.1 | music | 11 |
| 1.3.2.1 | agent | 16 |
| 1.3.2.2 | mcp | 6 |
| 1.3.2.3 | mcpkey | 6 |
| 1.3.2.4 | openai | 3 |
| 1.3.2.5 | anthropic | 1 |
| 1.3.2.6 | llm | 2 |
| 1.3.3.1 | plugin | 34 |
| 1.3.3.2 | pluginclone | 2 |
| 1.3.3.3 | pluginfolder | 8 |
| 1.3.3.4 | plugininstance | 1 |
| 1.3.3.5 | pluginloglevel | 3 |
| 1.3.3.6 | plugintarget | 3 |
| 1.3.4 | workflow | 17 |
| 1.3.5 | rule | 14 |
| 1.3.6 | recommend | 17 |
| 1.3.7 | notification | 16 |
| 1.3.8 | message + webhook | 11 + 2 = 13 |
| 1.3.9 | danmaku | 11 |
| 1.3.10 | widget | 7 |
| 1.3.11 | annualreport | 1 |
| 1.3.12 | github | 11 |
| 1.4.1 | bangumi | 5 |
| 1.4.2 | anilist | 8 |
| 1.4.3 | discover | 6 |

**合计**：1.3 = 203（11+34+51+17+14+17+16+13+11+7+1+11），1.4 = 19（5+8+6），**总计 222 个端点**（静态扫描与表格逐行核对一致）。

**去重说明与注意**
- `module` 实际挂在 `/api/v1/system/*`（经 `system.py:106` extend），已在 1.1.9 小节完整列出，本部分不重复列出也不计入 222。
- `identifier` 同属 `/api/v1/system` 前缀，已在 1.1.10 小节列出，本部分不重复列出。
- `github` 的 5 个初始化子路由路径在 `/api/v1/login/github-auth/*`，与 1.1 节的 login 域路径空间相邻，但定义与职责属 `github.py`，由本部分列出并计入。
- `llm` 的 OAuth 回调端点（`GET /api/v1/llm/provider-auth/callback/{provider_id}`）无显式鉴权依赖，依赖 `state` 参数由提供商运行时校验（源码见 `llm.py:68-85`）。
- `plugin` 的 `GET /api/v1/plugin/remotes` 无标准鉴权依赖，仅校验 Query `token == "moviepilot"`（`plugin.py:636-644`）。
- 表单 Schema 的字段级结构（`conf` 数组每项的子字段）由各插件 `get_form()` 自定，宿主没有统一 DTO；本文只能确认其类型为 `Optional[List[Dict[str, Any]]]` 及 `model` 合并规则，具体字段集“源码未明确”。

## 2. 核心数据表 Schema 摘要

> 源码快照：`历史只读快照（未随仓库分发）`（只读）。以下路径均相对该快照根；行号以当前快照为准。
>
> 引用约定：`相对路径.py:行号` 为完整引用；表格同一行或同一小节后续出现的 `:行号` 是前文已给出完整路径的简写（例如“载荷模型”列中的 `:121` 指 `app/runtime/event/contracts.py:121`）。

### 2.1 ORM 约定与公共规则

- **基类**：`Base` 继承 SQLAlchemy `DeclarativeBase`（`app/db/base.py:53`）。42 张表的 `id` 使用 `get_id_column()`（见下）；其余列使用 `mapped_column()` + `Mapped[]` 注解；基类刻意不提供 `__allow_unmapped__`（`app/db/base.py:57-68`）。
- **表名**：`Base.__tablename__` 是 `declared_attr.directive`，返回 `cls.__name__.lower()`（`app/db/base.py:180-182`）。`app/db/models/authorization.py` 的 4 个类显式声明 `__tablename__`（`app/db/models/authorization.py:16`、`:53`、`:68`、`:78`），值分别为 `channelauthorization`、`channelbinding`、`channelinboundreceipt`、`channelruletaskgrant`，与类名小写结果一致；其余 42 个类依赖默认派生。46 张表名全部唯一。
- **主键**：42 张表使用 `id = get_id_column()`；`get_id_column()` 读取 `DB_TYPE`，PostgreSQL 分支返回 `mapped_column(Integer, Identity(start=1, cycle=True), primary_key=True)`，其他（SQLite）分支返回 `mapped_column(Integer, Sequence('id'), primary_key=True)`（`app/db/base.py:41-50`）。4 张渠道表使用显式字符串主键：`channelauthorization.id: String(32)`（`app/db/models/authorization.py:18`）、`channelbinding.id: String(64)`（`:55`）、`channelinboundreceipt.id: String(64)`（`:69`）、`channelruletaskgrant.id: String(32)`（`:79`）。
- **公共字段**：没有统一的创建/更新时间或软删除 Mixin。`lst_mod_date` 仅出现在 `site`（`app/db/models/site.py:61`，注释“创建时间”）、`sitestatistic`（`app/db/models/sitestatistic.py:33`，注释“最后访问时间”）、`mediaserveritem`（`app/db/models/mediaserver.py:51`，注释“同步时间”），类型为 `String`，默认本地时间文本 `%Y-%m-%d %H:%M:%S`。其余时间字段逐模型定义：多数为 `String`（如 `created_at: String(40)` 或 `date: String`）；`channelauthorization`/`channelbinding`/`channelinboundreceipt`（`app/db/models/authorization.py:39-40`、`:60`、`:70`）、`mcpapikey`（`app/db/models/mcpkey.py:38-42`）、`mediaserverfavorite`（`app/db/models/mediaserverfavorite.py:51`）、`widgetregistration`（`app/db/models/widget.py:28`）使用 `Float` UTC Unix 秒；`passkey.created_at`/`last_used_at` 使用 `DateTime`（`app/db/models/passkey.py:66-68`）。
- **物理外键**：`app/db/models` 下共 8 个 `ForeignKey`：
  1. `userconfig.username → user.name`，`onupdate="CASCADE"`、`ondelete="CASCADE"`，名 `fk_userconfig_username_user`（`app/db/models/userconfig.py:22-31`）。
  2. `passkey.user_id → user.id`，`ondelete="CASCADE"`，名 `fk_passkey_user_id_user`（`app/db/models/passkey.py:45-54`）。
  3. `downloadtask.history_id → downloadhistory.id`，`ondelete="SET NULL"`（`app/db/models/downloadtask.py:26-28`）。
  4. `mediaserverfavorite.user_id → user.id`，`ondelete="CASCADE"`（`app/db/models/mediaserverfavorite.py:25-29`）。
  5. `mcpapikey.user_id → user.id`，`ondelete="CASCADE"`（`app/db/models/mcpkey.py:20-24`）。
  6. `transferexecutionstep.task_id → transferpending.task_id`，`ondelete="CASCADE"`（`app/db/models/transferexecutionstep.py:37-41`）。
  7. `webpushsubscription.user_id → user.id`，`ondelete="CASCADE"`（`app/db/models/webpush.py:30`）。
  8. `widgetregistration.user_id → user.id`，`ondelete="CASCADE"`（`app/db/models/widget.py:22`）。
- **唯一约束/唯一索引**：`UniqueConstraint` 见 `userconfig`（`username,key`，`app/db/models/userconfig.py:39-43`）、`mediaserverfavorite`（`owner,server,item_id`，`app/db/models/mediaserverfavorite.py:54-59`）、`musicartistalias`（`musicbrainz_artist_id,alias_key`，`app/db/models/musicartistalias.py:31-35`）、`outboxmessage`（`event_key`，`app/db/models/outbox.py:33`）、`pluginidentity`（`normalized_plugin_id`，`app/db/models/pluginidentity.py:39-42`）、`plugininstallation`（`transaction_id`，`app/db/models/plugininstallation.py:35-38`）、`plugininstance`（`instance_id`，`app/db/models/plugininstance.py:84`）、`searchsession`（`task_id`，`app/db/models/searchsession.py:21`）、`subscriptionsearchbatch`（`batch_id`，`app/db/models/subscriptionsearch.py:36`）、`subscriptionsearchtask`（`task_id`、`active_key`，`app/db/models/subscriptionsearch.py:72-73`）、`subscriptionsitebudget`（`site_id`，`app/db/models/subscriptionsearch.py:106`）、`transferexecutionstep`（`operation_id`、`task_id,ordinal`，`app/db/models/transferexecutionstep.py:62-67`）、`transferpending`（`task_id`，`app/db/models/transferpending.py:171`）、`transfersettlementreceipt`（`task_id,settlement_revision`，`app/db/models/transfersettlementreceipt.py:36-40`）、`widgetregistration`（`registration_id`、`user_id,installation_id`，`app/db/models/widget.py:31-32`）、`mcpapikey`（`key_id`，`app/db/models/mcpkey.py:45`）。唯一索引（`Index(..., unique=True)`）见各表行；列级 `unique=True` 见 `downloadhistory.task_reference`（`app/db/models/downloadhistory.py:69`）、`passkey.credential_id`（`app/db/models/passkey.py:56`）、`locallibraryrevision.library`（`app/db/models/mediaserver.py:292`）、`webpushsubscription.endpoint_digest`（`app/db/models/webpush.py:26`）、`subscribeactivity.event_id`（`app/db/models/subscribeactivity.py:20`）。
- **CheckConstraint**：`media_identity_constraint(table)` 共用于 7 张表（`downloadfailure`、`downloadhistory`、`downloadpending`、`mediaserveritem`、`subscribe`、`subscribehistory`、`transferhistory`，见 `app/db/models/downloadfailure.py:63`、`app/db/models/downloadhistory.py:92`、`app/db/models/downloadpending.py:59`、`app/db/models/mediaserver.py:56`、`app/db/models/subscribe.py:165`、`app/db/models/subscribehistory.py:122`、`app/db/models/transferhistory.py:143`），SQL 为“两列同时为 NULL，或 `media_source` 非空、小写、无 `:`/空格且长度 ≤64 且 `media_id` 非空且不为 `'0'`”，约束名 `ck_<table>_media_identity`（`app/db/models/_constraints.py:12-28`）。注：`app/db/models/_identity.py:29` 的说明文字写“这六张表”，但按当前源码实际是 7 处 `media_identity_constraint` 调用（7 张表）。另有 `agentinvocation` 的状态检查 `status IN ('running','succeeded','failed','pending','unknown')`（`app/db/models/agentinvocation.py:35-38`），以及 `pluginidentity` 的两条检查：`normalized_plugin_id` 非空且等于小写（`app/db/models/pluginidentity.py:43-47`）、`revision >= 1`（`:48`）。
- **媒体身份写入不变量**：`_identity.py` 在模块导入时向 `Mapper` 注册 `before_insert`/`before_update` 监听（`app/db/models/_identity.py:59-71`）；凡映射列同时包含 `media_source` 与 `media_id` 的模型，写入前会把身份归一；半对/非法/零值身份会被清空两列并记录告警（`app/db/models/_identity.py:25-56`）。这是 ORM 层的统一兜底，与上述 7 张表的 DB 检查约束并存。
- **会话与事务**：`Base.create/get/update/delete/list/truncate` 及 `async_*` 版本都是显式会话原语，只在调用方 `Session`/`AsyncSession` 中暂存或查询，不自行提交、回滚或关闭事务（`app/db/base.py:66-68`、`:74-172`）；`DbOper` 持有可注入会话（`app/db/base.py:188-197`）。基类文档明确“宿主业务代码应通过 Oper 或 Application Command 使用这些能力，插件不得直接依赖宿主模型”（`app/db/base.py:66-68`）。

### 2.2 表总数与计数方法

- **扫描范围**：`app/db/models/*.py` 共 42 个文件：39 个实体模块 + `__init__.py` + `_constraints.py` + `_identity.py`。后三者不声明表（`app/db/models/_constraints.py:2` 明确“本模块不声明任何表”；`app/db/models/_identity.py` 仅注册监听）。
- **计数方法**：用 Python `ast` 遍历上述 42 个文件，统计直接继承 `Base` 的顶层 `ClassDef`，并对每个类读取显式 `__tablename__`，否则按 `Base.__tablename__` 规则取类名小写。结果：**46 个模型类 = 46 张表**（46 个表名互不重复）。
- **为什么不能只看 `__init__.py`**：`_MODEL_EXPORTS` 只列出 39 个公开名（`app/db/models/__init__.py:10-80`）；`load_all_models()` 另外显式导入 `authorization`、`webpush`、`downloadtask` 三个模块（`app/db/models/__init__.py:83-91`），覆盖 4 个渠道表 + `WebPushSubscription` + `DownloadTask`；`LocalLibraryRevision` 与 `MediaServerItem` 同在 `mediaserver.py`（`app/db/models/mediaserver.py:285`），但不在 `_MODEL_EXPORTS` 中。因此完整清单为 39 个导出名 + 4 个渠道模型 + `WebPushSubscription` + `DownloadTask` + `LocalLibraryRevision` = 46。

### 2.3 用户与认证

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `user` | `User`（`app/db/models/user.py:17`） | `id`（`get_id_column()`，`:23`） | 唯一索引 `ux_user_name(name)`（`:49`） | `name: String` 用户名（`:25`）；`account_type: String(16)` 默认 `local`（`:27`）；`email`（`:29`）；`hashed_password`（`:31`）；`is_active`（`:33`）；`is_superuser`（`:35`）；`avatar`（`:37`）；`is_otp`/`otp_secret`（`:39`、`:41`）；`permissions`/`settings`: JSON（`:43`、`:45`）；`notification_identity: String(32)` 不可变通知身份（`:47`）。用途：用户账号、认证、权限与个性化设置。 |
| `userconfig` | `UserConfig`（`app/db/models/userconfig.py:15`） | `id`（`:20`） | FK `username → user.name`，`onupdate/ondelete CASCADE`（`:24-29`）；`UniqueConstraint(username,key)` 名 `uq_userconfig_username_key`（`:39-43`） | `username: String` 用户名（`:22-31`）；`key: String` 配置键（`:33`）；`value: JSON` 值（`:35`）。用途：按用户隔离的 KV 配置。 |
| `passkey` | `PassKey`（`app/db/models/passkey.py:37`） | `id`（`:43`） | FK `user_id → user.id`，`ondelete CASCADE`，名 `fk_passkey_user_id_user`（`:45-54`），`user_id` 索引（`:53`）；`credential_id` 唯一 + 索引（`:56`）；`rp_id` 索引（`:74`） | `user_id: Integer`（`:45-54`）；`credential_id: String`（`:56`）；`public_key: Text`（`:58`）；`sign_count: Integer`（`:60`）；`name: String`（`:62`）；`aaguid`（`:64`）；`created_at`/`last_used_at: DateTime`（`:66`、`:68`）；`is_active: Boolean`（`:70`）；`transports`（`:72`）；`rp_id`（`:74`）；`platform`（`:76`）；`user_handle`（`:78`）。用途：WebAuthn 通行密钥凭证。 |
| `channelauthorization` | `ChannelAuthorization`（`app/db/models/authorization.py:11`） | `id: String(32)` 随机成员身份（`:18`） | 唯一索引 `ux_channel_authorization_sender(notification_id,sender_id)`（`:45`） | `notification_id: String(128)` 通知配置身份（`:20`）；`channel: String(64)`（`:22`）；`sender_id: String(256)`（`:23`）；`display_name: String(256)`（`:25`）；`status: String(16)` 申请/批准/拒绝/停用（`:27`）；`role: String(16)`（`:29`）；`scopes: JSON`（`:30`）；`user_id: Integer`（`:32`）；`user_identity: String(32)` 不可变账号身份（`:34`）；`linked_user_id: Integer`（`:35`）；`aliases: JSON`（`:37`）；`created_at`/`updated_at: Float` UTC Unix 秒（`:39-40`）；`origin: String(16)`（`:41`）；`reviewed_by: Integer`（`:43`）。用途：渠道成员授权记录。 |
| `channelbinding` | `ChannelBinding`（`app/db/models/authorization.py:48`） | `id: String(64)` 随机码 SHA-256 摘要（`:55`） | 无额外索引/约束（`:48-60`） | `user_id: Integer`（`:57`）；`user_identity: String(32)`（`:58`）；`expires_at: Float` UTC Unix 秒（`:60`）。用途：网页账号发起的一次性渠道关联凭据。 |
| `channelinboundreceipt` | `ChannelInboundReceipt`（`app/db/models/authorization.py:63`） | `id: String(64)` 摘要（`:69`） | `expires_at` 索引（`:70`） | `id` 为连接与事件 ID 的组合摘要；`expires_at: Float` UTC Unix 秒（`:69-70`）。用途：可信入站事件短时去重回执。 |
| `channelruletaskgrant` | `ChannelRuleTaskGrant`（`app/db/models/authorization.py:73`） | `id: String(32)`（`:79`） | `member_id` 索引（`:80`） | `member_id: String(32)`（`:80`）；`member_version: Float`（`:81`）；`policy_revision: Integer`（`:82`）；`scopes: JSON`（`:83`）。用途：规则定时任务的权限快照。 |
| `widgetregistration` | `WidgetRegistration`（`app/db/models/widget.py:11`） | `id`（`:16`） | FK `user_id → user.id`，`ondelete CASCADE`（`:22`）；`UniqueConstraint(registration_id)`（`:31`）；`UniqueConstraint(user_id,installation_id)`（`:32`）；`owner` 索引（`:33`） | `registration_id: String(36)`（`:18`）；`installation_id: String(36)`（`:20`）；`user_id: Integer`（`:22`）；`owner: String(32)` 不可变账号身份（`:24`）；`secret_digest: String(64)` Bearer 的 SHA-256（`:26`）；`expires_at: Float` UTC Unix 秒（`:28`）。用途：小组件专用凭据。 |

### 2.4 系统配置

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `systemconfig` | `SystemConfig`（`app/db/models/systemconfig.py:16`） | `id`（`:23`） | 唯一索引 `ux_systemconfig_key(key)`（`:21`） | `key: String` 配置键（`:25`）；`value: JSON` 配置值（`:27`）。用途：系统运行配置 KV。 |

### 2.5 站点

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `site` | `Site`（`app/db/models/site.py:17`） | `id`（`:21`） | `domain` 索引（`:25`） | `name`（`:23`）；`domain` 域名 Key（`:25`）；`url`（`:27`）；`pri` 优先级默认 1（`:29`）；`rss`（`:31`）；`cookie`（`:33`）；`ua`（`:35`）；`apikey`（`:37`）；`token`（`:39`）；`proxy`（`:41`）；`filter`（`:43`）；`render`（`:45`）；`public`（`:47`）；`note: JSON`（`:49`）；流控 `limit_interval`/`limit_count`/`limit_seconds`（`:51-55`）；`timeout` 默认 15（`:57`）；`is_active`（`:59`）；`lst_mod_date: String`（`:61`）；`downloader`（`:65`）。用途：站点配置与认证信息。 |
| `sitestatistic` | `SiteStatistic`（`app/db/models/sitestatistic.py:17`） | `id`（`:21`） | `domain` 索引（`:23`） | `domain`（`:23`）；`success`/`fail: Integer`（`:25`、`:27`）；`seconds: Integer` 平均耗时（`:29`）；`lst_state: Integer` 0 成功/1 失败（`:31`）；`lst_mod_date: String`（`:33`）；`note: JSON` 耗时记录（`:37`）。用途：站点请求成功率与耗时统计。 |
| `siteuserdata` | `SiteUserData`（`app/db/models/siteuserdata.py:17`） | `id`（`:21`） | 索引 `ix_siteuserdata_updated_day_id(updated_day,id)`、`ix_siteuserdata_domain_updated_day_updated_time(domain,updated_day,updated_time)`（`:63-66`） | `domain`/`name`/`username`/`userid`/`user_level`/`join_at`（`:23-33`）；`bonus`/`upload`/`download`/`ratio`/`seeding`/`leeching`/`seeding_size`/`leeching_size: Float`（`:35-49`）；`seeding_info: JSON`（`:51`）；`message_unread: Integer`、`message_unread_contents: JSON`（`:53`、`:55`）；`err_msg`（`:57`）；`updated_day`/`updated_time: String`（`:59`、`:61`）。用途：站点账号流量、积分、做种与未读消息快照。 |
| `siteicon` | `SiteIcon`（`app/db/models/siteicon.py:16`） | `id`（`:20`） | `domain` 索引（`:24`） | `name`（`:22`）；`domain`（`:24`）；`url`（`:26`）；`base64: String` 图标 Base64（`:28`）。用途：站点图标缓存。 |

### 2.6 订阅

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `subscribe` | `Subscribe`（`app/db/models/subscribe.py:46`） | `id`（`:51`） | 唯一索引 `uq_subscribe_identity_key(identity_key)`（`:164`）；媒体身份检查 `ck_subscribe_media_identity`（`:165`）；索引 `ix_subscribe_type_date(type,date)`、`ix_subscribe_media_identity(media_source,media_id)`（`:166-167`）；列索引 `name`、`media_source`、`media_id`、`state`、`username`、`owner_identity`（`:57`、`:66-67`、`:115`、`:123`、`:125`） | `activity_key: String(32)` 业务活动标识，默认 `uuid4().hex`（`:53`）；`identity_key: String(64)` 完整身份 SHA-256 仲裁键（`:55`）；`name`/`year`/`type`（`:57-61`）；`search_interval: Integer`（`:63`）；`keyword`（`:65`）；`media_source`/`media_id`（`:66-67`）；`music_type`（`:69`）；`total_tracks: Integer`、`downloaded_tracks: JSON`（`:71-73`）；`season: Integer`（`:75`）；`poster`/`backdrop`/`vote: Float`/`description`（`:77-83`）；过滤 `filter`/`include`/`exclude`（`:85-89`）；画质 `quality`/`resolution`/`effect`（`:91-95`）；音乐 `audio_quality`/`audio_format`、`min_bitrate`/`min_bit_depth`/`min_sample_rate: Integer`（`:97-105`）；`total_episode`/`start_episode`/`lack_episode: Integer`（`:107-111`）；`note: JSON`（`:113`）；`state` 默认 `N`（`:115`）；`last_search`/`last_update`/`date`（`:117-121`）；`username`（`:123`）；`owner_identity: String(32)`（`:125`）；`sites: JSON`（`:127`）；`downloader`（`:129`）；`best_version`/`best_version_full`（`:131-133`）；`current_priority`（`:135`）；`current_audio_format`/`current_bitrate`/`current_bit_depth`/`current_sample_rate`（`:137-143`）；`episode_priority: JSON`（`:145`）；`save_path`（`:147`）；`search_imdbid`（`:149`）；`manual_total_episode`（`:151`）；`custom_words`（`:153`）；`media_category_id`/`media_category`（`:155-157`）；`filter_groups: JSON`（`:159`）；`episode_group`（`:161`）。用途：影视与音乐订阅配置/状态（N 新建、R 订阅中、P 待定、S 暂停，见 `:114-115`）。 |
| `subscribehistory` | `SubscribeHistory`（`app/db/models/subscribehistory.py:18`） | `id`（`:22`） | 媒体身份检查 `ck_subscribehistory_media_identity`（`:122`）；索引 `ix_subscribehistory_type_date`、`ix_subscribehistory_date_id`、`ix_subscribehistory_media_identity`（`:123-125`）；列索引 `name`、`media_source`、`media_id`、`owner_identity`（`:26`、`:35-36`、`:81`） | `activity_key: String(32)` 与原订阅共享活动标识（`:24`）；`name`/`year`/`type`/`search_interval`/`keyword`/`media_source`/`media_id`/`music_type`/`total_tracks`/`season`/`poster`/`backdrop`/`vote`/`description`/`filter`/`include`/`exclude`/`quality`/`resolution`/`effect`/`audio_quality`/`audio_format`/`min_bitrate`/`min_bit_depth`/`min_sample_rate`/`total_episode`/`start_episode`（`:26-76`）；`date` 完成时间（`:78`）；`username`/`owner_identity`（`:80-81`）；`sites: JSON`（`:83`）；`best_version`/`best_version_full`/`current_priority`/`current_audio_format`/`current_bitrate`/`current_bit_depth`/`current_sample_rate`/`episode_priority`/`save_path`/`search_imdbid`/`custom_words`（`:85-105`）；分类 `media_category_id`/`media_category`/`classification_rule_id`/`classification_policy_revision`/`classification_source`（`:107-115`）；`filter_groups: JSON`/`episode_group`（`:117-119`）。用途：已完成订阅快照。 |
| `subscribeactivity` | `SubscribeActivity`（`app/db/models/subscribeactivity.py:13`） | `id`（`:18`） | `event_id` 列级唯一（`:20`）；索引 `ix_subscribeactivity_key_event(activity_key,event_id)`、`ix_subscribeactivity_key_time(activity_key,started_at,id)`、`ix_subscribeactivity_status_finished_id(status,finished_at,id)`（`:31-33`） | `activity_key: String(32)`（`:19`）；`event_id: String(64)`（`:20`）；`kind`/`source`/`status: String(24)`（`:21-23`）；`started_at: String(40)`（`:24`）；`finished_at: String(40)`（`:25`）；`counts`/`details`/`tracking: JSON`（`:26-28`）。用途：订阅业务活动持久记录。 |
| `subscriptionsearchbatch` | `SubscriptionSearchBatch`（`app/db/models/subscriptionsearch.py:13`） | `id`（`:18`） | `UniqueConstraint(batch_id)` 名 `uq_subscriptionsearchbatch_batch_id`（`:36`）；索引 `ix_subscriptionsearchbatch_state_created(state,created_at,id)`（`:37`） | `batch_id: String(64)`（`:19`）；`source`（`:20`）；`state` 默认 `queued`（`:21`）；`priority`（`:22`）；`total_count`/`finished_count`/`failed_count`/`cancelled_count`/`skipped_count`/`cancel_requested: Integer`（`:23-28`）；`created_at`/`updated_at`（`:29-30`）；`started_at`/`finished_at`（`:31-32`）；`last_error: Text`（`:33`）。用途：订阅搜索批次与聚合终态。 |
| `subscriptionsearchtask` | `SubscriptionSearchTask`（`app/db/models/subscriptionsearch.py:41`） | `id`（`:46`） | `UniqueConstraint(task_id)`、`UniqueConstraint(active_key)`（`:72-73`）；索引 `ix_subscriptionsearchtask_claim(state,priority,available_at,lease_expires_at,created_at,id)`、`ix_subscriptionsearchtask_batch_position(batch_id,position,id)`、`ix_subscriptionsearchtask_subscription(subscription_id,created_at,id)`（`:74-85`） | `task_id: String(64)`（`:47`）；`batch_id`（`:48`）；`subscription_id: Integer`（`:49`）；`active_key: String(128)` single-flight 键（`:50`）；`source`/`priority`/`position`（`:51-53`）；`state`/`phase` 默认 `queued`（`:54-55`）；`current_site_id: Integer`（`:56`）；`pending_site_ids: JSON` 剩余站点（`:58`）；`attempt_count`/`cancel_requested`（`:59-60`）；`lease_owner`/`lease_token`/`lease_expires_at`/`available_at`（`:61-64`）；`created_at`/`updated_at`/`started_at`/`finished_at`/`last_error: Text`（`:65-69`）。用途：带租约与恢复游标的订阅搜索任务。 |
| `subscriptionsitebudget` | `SubscriptionSiteBudget`（`app/db/models/subscriptionsearch.py:88`） | `id`（`:93`） | `UniqueConstraint(site_id)`（`:106`）；索引 `ix_subscriptionsitebudget_ready(next_allowed_at,lease_expires_at,site_id)`（`:107-112`） | `site_id: Integer`（`:94`）；`lease_owner`/`lease_token`/`lease_expires_at`（`:95-97`）；`next_allowed_at`（`:98`）；`consecutive_failures`/`success_streak: Integer`（`:99-100`）；`last_outcome`（`:101`）；`last_error: Text`（`:102`）；`updated_at`（`:103`）。用途：兜底搜索的站点唯一租约与错误冷却。 |
| `searchsession` | `SearchSession`（`app/db/models/searchsession.py:11`） | `id`（`:16`） | `UniqueConstraint(task_id)` 名 `uq_searchsession_task_id`（`:21`） | `task_id: String(64)`（`:17`）；`version: Integer` CAS 版本默认 0（`:18`）；`payload: Text` 不含凭据的页快照（`:19`）；`updated_at: String(40)`（`:20`）。用途：订阅搜索任务逐页检查点，一条任务一行。 |

### 2.7 下载

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `downloadhistory` | `DownloadHistory`（`app/db/models/downloadhistory.py:26`） | `id`（`:31`） | 媒体身份检查 `ck_downloadhistory_media_identity`（`:92`）；索引 `ix_downloadhistory_download_hash_date(download_hash,date)`、`ix_downloadhistory_date_id(date,id)`、`ix_downloadhistory_owner_date_id(owner_identity,date,id)`、`ix_downloadhistory_media_identity(media_source,media_id)`（`:93-96`）；列索引 `path`、`media_source`、`media_id`、`task_reference`（唯一）（`:33`、`:40-41`、`:69`） | `path` 保存路径（`:33`）；`type` 电影/电视剧/音乐（`:35`）；`title`/`year`（`:37-39`）；`media_source`/`media_id`（`:40-41`）；`music_type`（`:43`）；`seasons`/`episodes` 范围文本（`:45-47`）；`image`/`poster`（`:49-51`）；`downloader`/`download_hash`（`:53-55`）；`torrent_name`/`torrent_description`/`torrent_site`（`:57-61`）；`userid`/`username`（`:63-65`）；`owner_identity: String(32)`（`:67`）；`task_reference: String(64)` 内部新建提交标识，唯一（`:69`）；`channel`/`date`/`note: JSON`（`:71-75`）；分类字段 `media_category_id`/`media_category`/`classification_rule_id`/`classification_policy_revision`/`classification_source`（`:77-85`）；`episode_group`/`custom_words`（`:87-89`）。用途：下载历史记录。 |
| `downloadfiles` | `DownloadFiles`（`app/db/models/downloadhistory.py:385`） | `id`（`:390`） | 索引 `ix_downloadfiles_download_hash_state(download_hash,state)`、`ix_downloadfiles_fullpath_id(fullpath,id)`（`:406-409`）；`savepath` 列索引（`:398`） | `downloader`（`:392`）；`download_hash`（`:394`）；`fullpath` 完整路径（`:396`）；`savepath` 保存路径（`:398`）；`filepath` 相对路径/名称（`:400`）；`torrentname`（`:402`）；`state: Integer` 0 已删除/1 正常，默认 1（`:404`）。用途：下载任务关联文件清单。 |
| `downloadtask` | `DownloadTask`（`app/db/models/downloadtask.py:11`） | `id`（`:22`） | FK `history_id → downloadhistory.id`，`ondelete SET NULL`（`:26-28`）；唯一索引 `ux_downloadtask_downloader_hash(downloader,download_hash)`（`:31`）；`owner_identity` 索引（`:32`） | `downloader: String`（`:23`）；`download_hash: String`（`:24`）；`owner_identity: String(32)`（`:25`）；`history_id: Integer`（`:26-28`）。用途：下载器+Hash 最近一次新建任务的账号归属，不随下载历史清理而删除（`:2`、`:13-20`）。 |
| `downloadpending` | `DownloadPending`（`app/db/models/downloadpending.py:16`） | `id`（`:21`） | 媒体身份检查 `ck_downloadpending_media_identity`（`:59`）；唯一索引 `ux_downloadpending_pending_key(pending_key)`（`:60`）；索引 `ix_downloadpending_target_key`、`ix_downloadpending_subscription_id`、`ix_downloadpending_expires_at`（`:61-63`） | `pending_key`（`:23`）；`target_key` 媒体级目标键（`:25`）；`type`/`title`/`year`（`:27-31`）；`media_source`/`media_id`（`:33-34`）；`season: Integer`（`:36`）；`episodes: JSON`（`:38`）；`downloader`（`:40`）；`hashes: JSON`（`:42`）；`torrent_name`/`source`（`:44-46`）；`subscription_id: Integer`（`:48`）；`payload: JSON` 脱敏结算快照（`:50`）；`submitted_at`（`:52`）；`last_checked_at`（`:54`）；`expires_at`（`:56`）。用途：下载器已受理但任务信息尚未确认的待核对提交。 |
| `downloadfailure` | `DownloadFailure`（`app/db/models/downloadfailure.py:16`） | `id`（`:21`） | 媒体身份检查 `ck_downloadfailure_media_identity`（`:63`）；唯一索引 `ux_downloadfailure_fingerprint(fingerprint)`（`:64`）；索引 `ix_downloadfailure_next_retry_at`、`ix_downloadfailure_media_identity_site(type,media_source,media_id,site)`（`:65-66`） | `fingerprint` 资源失败指纹（`:23`）；`type`/`title`/`year`（`:25-29`）；`media_source`/`media_id`（`:31-32`）；`seasons`/`episodes`（`:34-36`）；`site: Integer`/`site_name`（`:38-40`）；`torrent_id`/`torrent_name`/`torrent_size: Float`（`:42-46`）；`downloader`/`source`（`:48-50`）；`error_message`（`:52`）；`retry_count` 默认 0（`:54`）；`first_failed_at`/`last_failed_at`/`next_retry_at`（`:56-60`）。用途：下载失败冷却与重试状态。 |

### 2.8 整理与历史

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `transferhistory` | `TransferHistory`（`app/db/models/transferhistory.py:45`） | `id`（`:49`） | 媒体身份检查 `ck_transferhistory_media_identity`（`:143`）；索引 `ix_transferhistory_status_date(status,date)`、`ix_transferhistory_date_id(date,id)`、`ix_transferhistory_media_identity(media_source,media_id)`（`:144-146`）；唯一索引 `ux_transferhistory_src_storage(src,src_storage)`、`ux_transferhistory_transfer_task_id(transfer_task_id)`（`:147-152`）；列索引 `src`、`title`、`media_source`、`media_id`、`download_hash`（`:59`、`:85`、`:89-90`、`:114`） | `transfer_task_id: String(64)` 失败 pending 的稳定任务标识（`:51`）；`transfer_settlement_revision: Integer`（`:53`）；`origin: String(16)` external 等来源（`:55`）；`registration: JSON` 外部登记证据（`:57`）；`src`/`src_storage` 默认 `local`（`:59-61`）；`src_fileitem: JSON`（`:63`）；`dest`/`dest_storage`（`:65-67`）；`dest_fileitem: JSON`（`:69`）；`mode` move/copy/link（`:71`）；`type`（`:73`）；分类字段 `media_category_id`/`category`/`classification_rule_id`/`classification_policy_revision`/`classification_source`（`:75-83`）；`title`/`year`（`:85-87`）；`media_source`/`media_id`/`music_type`（`:89-92`）；`total_tracks`/`audio_format`/`audio_lossless`/`bit_depth`/`sample_rate`/`bitrate`（`:94-104`）；`seasons`/`episodes`/`image`（`:106-110`）；`downloader`/`download_hash`（`:112-114`）；`status: Boolean` 成功状态默认 True（`:116`）；`errmsg`（`:118`）；`retry_count`/`auto_paused: Boolean`（`:120-121`）；`failure_stage`/`recovery_action`/`cleanup_status`/`cleanup_error`（`:123-126`）；`date`（`:128`）；`files: JSON`（`:130`）；`episode_group`/`episode_format`/`episode_detail`/`episode_offset`/`episode_part`（`:132-140`）。用途：整理/转移历史记录。 |
| `transferpending` | `TransferPending`（`app/db/models/transferpending.py:45`） | `id`（`:60`） | 唯一索引 `ux_transferpending_storage_path(storage,src_path)`（`:147`）；索引 `ix_transferpending_state_created(state,created_at,id)`、`ix_transferpending_recovery_lease(state,lease_expires_at,created_at,id)`、`ix_transferpending_execution_due(execution_state,retry_due_at,state,created_at,id)`（`:149-170`）；`UniqueConstraint(task_id)` 名 `uq_transferpending_task_id`（`:171`） | `task_id: String(64)` 默认 `uuid4().hex`（`:62`）；`storage`/`src_path`（`:66-68`）；`created_at`（`:70`）；`state: String(32)` 默认 `accepted`（`:72`）；`updated_at`（`:74`）；`last_error: Text`（`:79`）；`input_version`/`planning_input: JSON`/`input_fingerprint`（`:81-87`）；`checkpoint_version`/`checkpoint_payload: JSON`/`planned_at`（`:91-95`）；租约 `lease_owner`/`lease_token`/`lease_expires_at`/`heartbeat_at`（`:97-103`）；`attempt_count`（`:105`）；`execution_state` 默认 `not_started`（`:107`）；`execution_version`/`execution_payload: JSON`/`execution_fingerprint`（`:111-115`）；`retry_generation`/`retry_count`/`retry_due_at`/`retry_requested_by`/`retry_reason`（`:117-125`）；`manual_identity_authorization: JSON`（`:127`）；`settlement_revision`（`:129`）；`terminal_history_id: Integer`（`:131`）；`manual_review_revision`/`reviewed_at`/`reviewed_by`/`review_reason`/`review_decision`（`:133-143`）。用途：持久整理队列的准入、规划/执行检查点、租约与人工复核状态。 |
| `transferexecutionstep` | `TransferExecutionStep`（`app/db/models/transferexecutionstep.py:31`） | `id`（`:36`） | FK `task_id → transferpending.task_id`，`ondelete CASCADE`（`:37-41`）；`UniqueConstraint(operation_id)`（`:62`）；`UniqueConstraint(task_id,ordinal)`（`:63-67`）；索引 `ix_transferexecutionstep_task_state_ordinal(task_id,state,ordinal)`（`:68-73`） | `task_id: String(64)`（`:37-41`）；`operation_id: String(64)` 稳定外部操作标识（`:42`）；`checkpoint_fingerprint`（`:43`）；`ordinal: Integer`（`:44`）；`phase`（`:45`）；`kind: String(64)` 步骤类型（`:47`）；`state` 默认 `prepared`（`:48`）；`attempt_token`/`attempt_count`（`:49-50`）；`intent_version`/`intent_payload: JSON`（`:51-52`）；`result_version`/`result_payload: JSON`（`:53-54`）；`last_error: Text`（`:55`）；`prepared_at`/`started_at`/`completed_at`/`updated_at`（`:56-59`）。用途：一次稳定外部操作的意图、尝试身份与结果证据。 |
| `transfersettlementreceipt` | `TransferSettlementReceipt`（`app/db/models/transfersettlementreceipt.py:15`） | `id`（`:20`） | `UniqueConstraint(task_id,settlement_revision)` 名 `uq_transfersettlementreceipt_task_revision`（`:36-40`）；索引 `ix_transfersettlementreceipt_task_revision(task_id,settlement_revision)`、`ix_transfersettlementreceipt_history_id(history_id)`（`:41-49`） | `task_id: String(64)`（`:21`）；`history_id: Integer`（`:22`）；`settlement_revision: Integer`（`:23`）；`outcome: String(16)`（`:24`）；`execution_fingerprint: String(64)`（`:25`）；`lease_token: String(64)`（`:26`）；`history_status: Boolean`（`:27`）；`src`/`src_storage`（`:28-29`）；`pending_deleted: Boolean`（`:30`）；`error: Text`（`:31`）；`created_at`/`updated_at`（`:32-33`）。用途：按任务保存独立于最新历史投影的 durable 终态结算回执。 |

### 2.9 媒体服务器与本地库

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `mediaserveritem` | `MediaServerItem`（`app/db/models/mediaserver.py:20`） | `id`（`:24`） | 媒体身份检查 `ck_mediaserveritem_media_identity`（`:56`）；索引 `ix_mediaserveritem_library_browse(server,library,item_type,title)`、`ux_mediaserveritem_server_item_id(server,item_id)` 唯一、`ix_mediaserveritem_media_identity_type(media_source,media_id,item_type)`（`:57-62`）；列索引 `item_id`、`title`、`media_source`、`media_id`（`:30`、`:34`、`:42-43`） | `server` 服务器类型（`:26`）；`library` 媒体库 ID（`:28`）；`item_id` 服务器条目 ID（`:30`）；`item_type`（`:32`）；`title`（`:34`）；`title_initial: String(1)`（`:36`）；`original_title`/`year`（`:38-40`）；`media_source`/`media_id`（`:42-43`）；`path`（`:45`）；`seasoninfo: JSON` 季集（`:47`）；`note: JSON`（`:49`）；`lst_mod_date: String` 同步时间（`:51`）。用途：媒体服务器条目缓存。 |
| `locallibraryrevision` | `LocalLibraryRevision`（`app/db/models/mediaserver.py:285`） | `id`（`:291`） | `library` 列级唯一（`:292`） | `library: String(48)` 分库固定标识（`:292`）；`fingerprint: String(32)` 目录/文件/附属文件内容版本摘要（`:294`）。用途：与条目同事务发布的本地库目录指纹。 |
| `mediaserverfavorite` | `MediaServerFavorite`（`app/db/models/mediaserverfavorite.py:15`） | `id`（`:23`） | FK `user_id → user.id`，`ondelete CASCADE`（`:25-29`）；`UniqueConstraint(owner,server,item_id)` 名 `uq_mediaserverfavorite_owner_server_item`（`:54-59`）；索引 `ix_mediaserverfavorite_owner_created(owner,created_at,id)`（`:60`） | `user_id: Integer` 仅用于级联清理（`:25-29`）；`owner: String(32)` 不可变账号身份（`:31`）；`server: String(120)`（`:33`）；`server_type: String(40)`（`:35`）；`item_id: String(200)`（`:37`）；`item_type: String(40)`（`:39`）；`media_type: String(40)`（`:41`）；`title: String(500)`（`:43`）；`year: String(16)`（`:45`）；`link: String(1024)`（`:47`）；`use_cookies: Boolean`（`:49`）；`created_at: Float` UTC Unix 秒（`:51`）。用途：按用户隔离的媒体服务器收藏。 |

### 2.10 插件

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `plugindata` | `PluginData`（`app/db/models/plugindata.py:16`） | `id`（`:20`） | 唯一索引 `ix_plugindata_plugin_id_key(plugin_id,key)`（`:26`） | `plugin_id`（`:21`）；`key`（`:22`）；`value: JSON`（`:23`）。用途：插件持久化 KV 数据。 |
| `pluginidentity` | `PluginIdentity`（`app/db/models/pluginidentity.py:13`） | `id`（`:18`） | `UniqueConstraint(normalized_plugin_id)`（`:39-42`）；`CheckConstraint` normalized_plugin_id 非空且小写（`:43-47`）；`CheckConstraint(revision >= 1)`（`:48`） | `plugin_id: String(128)`（`:19`）；`normalized_plugin_id: String(128)`（`:20`）；`trusted_source_type`/`trusted_source_key`（`:21-22`）；`binding_basis`（`:23`）；`payload_source_type`/`payload_source_key`（`:24-25`）；`declared_version`（`:26`）；`package_generation`（`:27`）；`declared_metadata: JSON`（`:28-30`）；`payload_receipt`（`:31`）；`revision: Integer` 默认 1（`:32`）；`created_at`/`updated_at`/`bound_at`/`payload_applied_at`（`:33-36`）。用途：物理插件来源身份与版本。 |
| `plugininstallation` | `PluginInstallation`（`app/db/models/plugininstallation.py:13`） | `id`（`:18`） | `UniqueConstraint(transaction_id)`（`:35-38`）；`plugin_id`、`phase` 索引（`:39-40`） | `transaction_id: String(128)`（`:19`）；`plugin_id`（`:20`）；`phase: String(16)`（`:21`）；`membership_before`（`:22`）；`host_enabled_before`（`:24`）；`membership_target`（`:25`）；`identity_before_revision`/`identity_target_revision`（`:26-27`）；`package_existed`/`persistent_backup_existed`（`:28-29`）；`created_at`/`updated_at`（`:30-31`）；`schema_version` 默认 1（`:32`）。用途：插件安装事务的 membership、身份 CAS revision 与备份状态。 |
| `plugininstance` | `PluginInstance`（`app/db/models/plugininstance.py:25`） | `id`（`:63`） | `UniqueConstraint(instance_id)`（`:84`）；`source_plugin_id` 索引（`:85`）；条件唯一索引 `ux_plugininstance_default_target(source_plugin_id)`，仅 `is_default_target=true` 的行（`:89-95`） | `instance_id: String(128)`（`:64`）；`source_plugin_id: String(128)`（`:65`）；`plugin_name`/`plugin_desc`/`plugin_icon`（`:66-68`）；`is_default_target: Boolean`（`:71-73`）；`is_enabled: Boolean` 默认 false（`:74-76`）；`log_level`/`log_expires_at`（`:77-78`）；`config_data: JSON`（`:79`）；`created_at`/`updated_at`（`:80-81`）。用途：共享源码插件的运行实例描述与配置。 |

### 2.11 消息与通知

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `message` | `Message`（`app/db/models/message.py:16`） | `id`（`:20`） | 索引 `ix_message_reg_time_id(reg_time,id)`（`:47`） | `channel`（`:22`）；`source`（`:24`）；`mtype`（`:26`）；`title`（`:28`）；`text`（`:30`）；`image`（`:32`）；`poster`（`:34`）；`link`（`:36`）；`userid`（`:38`）；`reg_time`（`:40`）；`action: Integer` 0 接收/1 发送（`:42`）；`note: JSON` 附件（`:44`）。用途：已发送通知与消息历史。 |
| `outboxmessage` | `OutboxMessage`（`app/db/models/outbox.py:13`） | `id`（`:18`） | `UniqueConstraint(event_key)` 名 `uq_outboxmessage_event_key`（`:33`）；索引 `ix_outboxmessage_claim(status,next_retry_at,lease_until)`（`:34`） | `event_key: String(255)`（`:19`）；`topic: String(100)`（`:20`）；`payload_version` 默认 1（`:21`）；`payload: JSON`（`:22`）；`notification_progress: JSON`（`:23`）；`status` 默认 `pending`（`:24`）；`attempt`（`:25`）；`next_retry_at`（`:26`）；`lease_until`（`:27`）；`last_error: Text`（`:28`）；`created_at`/`completed_at`（`:29-30`）。用途：与业务事务原子提交、可认领重试的持久副作用 outbox。 |
| `webpushsubscription` | `WebPushSubscription`（`app/db/models/webpush.py:11`） | `id`（`:25`） | `endpoint_digest` 列级唯一（`:26`）；FK `user_id → user.id`，`ondelete CASCADE`（`:30`）；`owner` 索引（`:34`） | `endpoint_digest: String(64)` 完整端点 SHA-256（`:26`）；`endpoint: Text`（`:27`）；`p256dh: String(256)`（`:28`）；`auth: String(256)`（`:29`）；`user_id: Integer`（`:30`）；`owner: String(32)` 不可变账号通知身份（`:31`）；`revision: String(32)` 重新登记版本（`:32`）。用途：浏览器推送订阅。 |

### 2.12 Agent 与 MCP

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `agentchat` | `AgentChat`（`app/db/models/agentchat.py:17`） | `id`（`:22`） | 唯一索引 `ux_agentchat_history_key(history_key)`（`:65`）；索引 `ix_agentchat_session_user`、`ix_agentchat_user_updated`、`ix_agentchat_channel_updated`、`ix_agentchat_updated_id`（`:66-69`） | `session_id`（`:24`）；`client_session_id`（`:26`）；`user_id`/`username`（`:28-30`）；`channel`/`source`/`original_chat_id`（`:32-36`）；`title`/`preview`（`:38-40`）；`agent_messages: JSON`（`:42`）；`display_messages: JSON`（`:44`）；`display_epoch: String(36)`（`:46`）；`display_revision: BigInteger`（`:48`）；`history_key: String(64)`（`:50`）；`history_protected: Boolean`（`:52`）；`history_turns: JSON`（`:54`）；`history_pending_count`（`:56`）；`message_count`（`:58`）；`created_at`/`updated_at`（`:60-62`）。用途：Agent 会话索引与消息历史。 |
| `agentinvocation` | `AgentInvocation`（`app/db/models/agentinvocation.py:11`） | `id`（`:16`） | 唯一索引 `ix_agentinvocation_identity(principal_id,session_id,invocation_id)`（`:29-33`）；索引 `ix_agentinvocation_status_updated_id(status,updated_at,id)`（`:34`）；检查 `ck_agentinvocation_status`（`:35-38`） | `principal_id`/`session_id`/`invocation_id: String(255)`（`:17-19`）；`tool_name: String(128)`（`:20`）；`arguments_digest: String(64)`（`:21`）；`claim_token: String(32)`（`:22`）；`status: String(16)`（`:23`）；`summary: String(128)`（`:24`）；`created_at`/`updated_at`（`:25-26`）。用途：Agent 写工具调用的持久回执，不保存敏感参数或原始结果。 |
| `agenttask` | `AgentTask`（`app/db/models/agenttask.py:45`） | `id`（`:50`） | `enabled` 索引（`:88`）；`ix_agenttask_user_created(user_id,created_at,id)`（`:89`） | `name`（`:52`）；`content: Text`（`:54`）；`trigger_type` date/cron（`:56`）；`cron_expression`（`:58`）；`run_at`（`:60`）；`enabled: Boolean`（`:62`）；`user_id: String`（`:64`）；`username`（`:65`）；`execution_user_id: Integer`（`:67`）；`execution_user_identity: String(32)`（`:69`）；`execution_authorization_id: String(32)`（`:71`）；`session_id`/`channel`/`source`/`original_chat_id`（`:72-75`）；`last_status` 默认 `waiting`（`:77`）；`last_run_at`/`last_result: Text`/`last_run_id`（`:78-81`）；`run_count`（`:83`）；`created_at`/`updated_at`（`:84-85`）。用途：Agent 自主定时任务定义与最近执行投影。 |
| `agenttaskrun` | `AgentTaskRun`（`app/db/models/agenttaskrun.py:16`） | `id`（`:21`） | 唯一索引 `ix_agenttaskrun_run_id(run_id)`（`:52`）；索引 `ix_agenttaskrun_task_started(task_id,started_at,id)`、`ix_agenttaskrun_status_started_id(status,started_at,id)`（`:53-54`） | `run_id`（`:23`）；`task_id: Integer`（`:25`）；`trigger_source`（`:26`）；任务上下文快照 `name`/`content`/`trigger_type`/`cron_expression`/`run_at`/`user_id`/`username`/`execution_user_id`/`execution_user_identity`/`execution_authorization_id`/`session_id`/`channel`/`message_source`/`original_chat_id`（`:28-44`）；`status` running/success/failed/interrupted（`:45-46`）；`started_at`/`finished_at`/`result: Text`（`:47-49`）。用途：Agent 定时任务的一次真实执行记录。 |
| `mcpapikey` | `McpApiKey`（`app/db/models/mcpkey.py:11`） | `id`（`:16`） | FK `user_id → user.id`，`ondelete CASCADE`（`:20-24`）；`UniqueConstraint(key_id)`（`:45`）；`user_id`、`owner` 索引（`:46-47`） | `key_id: String(36)`（`:18`）；`user_id: Integer`（`:20-24`）；`owner: String(32)`（`:26`）；`name: String(64)`（`:28`）；`key_prefix: String(16)`（`:30`）；`secret_digest: String(64)`（`:32`）；`read_only: Boolean`（`:34`）；`scopes: String(128)`（`:36`）；`created_at`/`expires_at`/`last_used_at: Float` UTC Unix 秒（`:38-42`）。用途：用户个人 MCP API 密钥（仅存摘要）。 |

### 2.13 工作流

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `workflow` | `Workflow`（`app/db/models/workflow.py:18`） | `id`（`:23`） | 索引 `ix_workflow_trigger_type_state(trigger_type,state)`（`:67`）；列索引 `name`、`state`（`:25`、`:37`） | `name`（`:25`）；`description`（`:27`）；`timer`（`:29`）；`trigger_type` 默认 `timer`，timer/event/manual（`:31`）；`event_type`（`:33`）；`event_conditions: JSON`（`:35`）；`state` 默认 `W`，W/R/P/S/F（`:37`）；`definition_revision` 默认 0（`:39-44`）；`current_action`（`:46`）；`result`（`:48`）；`run_count`（`:50`）；`actions: JSON`（`:52`）；`flows: JSON`（`:54`）；`context`/`execution_config`/`execution_state: JSON`（`:56-60`）；`add_time`/`last_time`（`:62-64`）。用途：工作流定义与执行状态。 |

### 2.14 其他

| 表名 | ORM 类（源码） | 主键 | 索引/唯一/约束（源码） | 核心字段与用途（源码） |
|---|---|---|---|---|
| `musicartistalias` | `MusicArtistAlias`（`app/db/models/musicartistalias.py:15`） | `id`（`:39`） | `UniqueConstraint(musicbrainz_artist_id,alias_key)` 名 `ux_musicartistalias_artist_key`（`:31-35`）；`alias_key` 索引（`:36`） | `musicbrainz_artist_id: String(36)`（`:40`）；`canonical_name: String(500)`（`:41`）；`alias_name: String(500)`（`:42`）；`alias_key: String(500)` 标准化匹配键（`:43`）；`alias_locale: String(35)`（`:44`）；`alias_type: String(100)`（`:45`）；`alias_primary: Boolean`（`:46`）；`display_name: String(500)`（`:47`）。用途：MusicBrainz 艺人规范名与已确认别名映射。 |

### 2.15 表间逻辑关联

物理外键只有 2.1 列出的 8 条。以下关联均由字段命名、模型注释或查询代码体现，**没有物理外键**（除注明“物理 FK”者），不是数据库强制约束：

- **账号身份锚点**：`User.notification_identity: String(32)`（`app/db/models/user.py:47`）是多个表的归属身份。`MediaServerFavorite.owner` 注释明确对应用户 `notification_identity`（`app/db/models/mediaserverfavorite.py:19-20`）；`WebPushSubscription.owner` 为不可变账号通知身份（`app/db/models/webpush.py:21`）；`McpApiKey.owner`、`WidgetRegistration.owner` 为不可变账号身份（`app/db/models/mcpkey.py:25-26`、`app/db/models/widget.py:23-24`）；`ChannelAuthorization.user_identity`、`ChannelBinding.user_identity` 为业务账号不可变身份（`app/db/models/authorization.py:33-34`、`:57-58`），`ChannelAuthorization` 写入时取 `user.notification_identity`（`app/db/oper/authorization.py:136`），`ChannelBinding` 锁定/确认时与 `user.notification_identity` 校验（`app/db/oper/authorization.py:202-218`）。`Subscribe.owner_identity`、`SubscribeHistory.owner_identity`、`DownloadHistory.owner_identity`、`DownloadTask.owner_identity`、`AgentTask.execution_user_identity`、`AgentTaskRun.execution_user_identity` 同为不可变账号身份（`app/db/models/subscribe.py:124-125`、`app/db/models/subscribehistory.py:81`、`app/db/models/downloadhistory.py:66-67`、`app/db/models/downloadtask.py:25`、`app/db/models/agenttask.py:66-69`、`app/db/models/agenttaskrun.py:37-38`）。其中 `user_id` 有物理 FK 的仅 `passkey`、`mediaserverfavorite`、`mcpapikey`、`webpushsubscription`、`widgetregistration`；`channelauthorization.user_id`、`channelbinding.user_id`、`agenttask.execution_user_id` 等无物理 FK。
- **渠道授权**：`ChannelRuleTaskGrant.member_id: String(32)` 关联 `ChannelAuthorization.id`（`app/db/models/authorization.py:75-80` 注释“关联原成员”）；无物理 FK。`ChannelRuleTaskGrant.member_version` 为快照版本值，源码未声明它对应哪个列（`app/db/models/authorization.py:81`）。
- **站点域**：`SiteStatistic.domain`、`SiteUserData.domain`、`SiteIcon.domain` 与 `Site.domain` 同名，模型各自提供 `get_by_domain` 查询（`app/db/models/sitestatistic.py:39-45`、`app/db/models/siteuserdata.py:68-85`、`app/db/models/siteicon.py:30-36`）；无物理 FK。`Site.domain` 仅索引、不唯一（`app/db/models/site.py:25`）。
- **订阅域**：`Subscribe.activity_key`（`app/db/models/subscribe.py:52-53`）、`SubscribeHistory.activity_key`（`app/db/models/subscribehistory.py:23-24`）、`SubscribeActivity.activity_key`（`app/db/models/subscribeactivity.py:19`）通过同一活动标识逻辑关联（`SubscribeHistory` 注释“与原订阅共享活动标识”，`SubscribeActivity` 注释“由当前订阅或完成历史共同维持归属”，`app/db/models/subscribeactivity.py:15`）。`SubscribeActivity.event_id` 与 `SubscriptionSearchTask.task_id` 在查询中被等值连接（`app/db/adapters/subscriptionstatus.py:188`、`app/db/maintenance.py:152`）；无物理 FK。`SubscribeHistory` 是完成订阅的快照，没有 `subscribe_id` 列（`app/db/models/subscribehistory.py:18-126`）。
- **订阅搜索域**：`SearchSession.task_id` 与 `SubscriptionSearchTask.task_id` 逻辑一对一（`SearchSession` 注释“一条订阅搜索任务一行”，`app/db/models/searchsession.py:13`；`app/db/oper/searchsession.py:33` 按 `task_id` 等值查询）；`SubscriptionSearchTask.batch_id` ↔ `SubscriptionSearchBatch.batch_id`；`SubscriptionSearchTask.subscription_id` ↔ `Subscribe.id`；`SubscriptionSearchTask.current_site_id`/`pending_site_ids` ↔ `Site.id`；`SubscriptionSiteBudget.site_id` ↔ `Site.id`（`app/db/models/subscriptionsearch.py:47-58`、`:94`）。以上均无物理 FK。
- **下载域**：`DownloadFiles.download_hash` 与 `DownloadHistory.download_hash` 逻辑关联；孤儿清理直接以 `exists(select(DownloadHistory.id).where(DownloadHistory.download_hash == cls.download_hash))` 判定（`app/db/models/downloadhistory.py:461-465`），无物理 FK。`DownloadPending.subscription_id` 注释“关联订阅主键；非订阅来源为 None”（`app/db/models/downloadpending.py:47-48`），无物理 FK。`DownloadTask.history_id` 是物理 FK 到 `DownloadHistory.id`（`ondelete SET NULL`，`app/db/models/downloadtask.py:26-28`）；`DownloadTask.downloader`/`download_hash` 与 `DownloadHistory` 的同名字段逻辑对应（`app/db/models/downloadtask.py:13-20`）。`DownloadFailure.fingerprint` 是独立资源失败指纹，无外键。
- **整理域**：`TransferHistory.transfer_task_id` 注释“失败 pending 当前映射使用的稳定整理任务标识”（`app/db/models/transferhistory.py:50-51`），并有唯一索引（`:148-152`），对应 `TransferPending.task_id`（`app/db/models/transferpending.py:62`）；`TransferPending.terminal_history_id` 注释“失败终态保留的整理历史标识”（`app/db/models/transferpending.py:130-131`），对应 `TransferHistory.id`；`TransferSettlementReceipt.task_id` 对应 `TransferPending.task_id`、`history_id` 对应 `TransferHistory.id`（`app/db/models/transfersettlementreceipt.py:21-22`）；以上无物理 FK。`TransferExecutionStep.task_id` 是唯一有物理 FK 的整理子表，`ondelete CASCADE` 指向 `TransferPending.task_id`（`app/db/models/transferexecutionstep.py:37-41`）。
- **媒体服务器域**：`MediaServerFavorite.server`/`item_id` 与 `MediaServerItem.server`/`item_id` 逻辑对应（`MediaServerFavorite` 注释 server 为媒体服务器配置名称、item_id 为服务器分配的条目标识，`app/db/models/mediaserverfavorite.py:32-37`；`MediaServerItem` 有唯一索引 `(server,item_id)`，`app/db/models/mediaserver.py:58`）；无物理 FK。`LocalLibraryRevision.library` 与 `MediaServerItem.library` 为本地库标识（`app/db/models/mediaserver.py:28`、`:290-294`），无物理 FK。
- **插件域**：`PluginInstance.instance_id`/`source_plugin_id`（`app/db/models/plugininstance.py:63-65`）、`PluginData.plugin_id`（`app/db/models/plugindata.py:21`）、`PluginIdentity.plugin_id`（`app/db/models/pluginidentity.py:19`）、`PluginInstallation.plugin_id`（`app/db/models/plugininstallation.py:20`）同为插件 ID 字符串，无物理 FK；`PluginInstallation.identity_before_revision`/`identity_target_revision` 逻辑对应 `PluginIdentity.revision`（`app/db/models/plugininstallation.py:26-27`、`app/db/models/pluginidentity.py:32`），无物理 FK。
- **Agent 域**：`AgentTaskRun.task_id` 对应 `AgentTask.id`（`app/db/models/agenttaskrun.py:24-25`；`begin_run` 以认领到的 `AgentTask.id` 写入，`:106-108`），无物理 FK。`AgentChat.session_id`、`AgentTask.session_id`、`AgentTaskRun.session_id` 为同一会话 ID 字符串（`app/db/models/agentchat.py:23-24`、`app/db/models/agenttask.py:72`、`app/db/models/agenttaskrun.py:41`），无物理 FK。`AgentTask.execution_authorization_id`/`AgentTaskRun.execution_authorization_id` 为渠道授权主体身份（`app/db/models/agenttask.py:70-71`、`app/db/models/agenttaskrun.py:39-40`），逻辑对应 `ChannelAuthorization.id`（`app/db/oper/authorization.py:262`、`:282` 用 `execution_authorization_id == member.id` 查询），无物理 FK。
- **工作流域**：`Workflow.event_type` 记录事件类型名（`trigger_type='event'` 时使用，`app/db/models/workflow.py:30-33`），与 `EventType` 的字符串值逻辑对应；无物理 FK。
- **独立域**：`OutboxMessage` 为持久副作用 outbox（`event_key` 唯一、`topic` 为投递主题字符串，`app/db/models/outbox.py:13-34`）；`Message` 为通知/消息历史（`app/db/models/message.py:16-48`）；`MusicArtistAlias` 为 MusicBrainz 艺人名映射（`app/db/models/musicartistalias.py:15-47`）；`Workflow` 独立；它们与其他表无物理外键。

### 2.16 核心表字段明细

以下 8 张核心表列出全部映射列（`id` 均为 `get_id_column()` 主键；可空/默认取自 `mapped_column` 声明）。字段表「可空/默认」列中的「index / 唯一索引」均指**表级索引口径**（模型 `__table_args__` 中的 `Index(...)` / `UniqueConstraint(...)`，不是 `mapped_column(index=True)`），索引名见各行说明。

#### 2.16.1 `user`（`User`，`app/db/models/user.py:17`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/user.py:23` | SQLite `Sequence('id')` / PostgreSQL `Identity` |
| `name` | String | NOT NULL | `app/db/models/user.py:25` | 用户名；唯一索引 `ux_user_name`（`:49`） |
| `account_type` | String(16) | NOT NULL；default/server_default `local` | `app/db/models/user.py:27` | 账号类型；渠道内部身份不接受网页登录或账号管理（`:26`） |
| `email` | String | 可空 | `app/db/models/user.py:29` | 邮箱 |
| `hashed_password` | String | 可空 | `app/db/models/user.py:31` | 加密后密码 |
| `is_active` | Boolean | 可空；default True | `app/db/models/user.py:33` | 是否启用 |
| `is_superuser` | Boolean | 可空；default False | `app/db/models/user.py:35` | 是否管理员 |
| `avatar` | String | 可空 | `app/db/models/user.py:37` | 头像 |
| `is_otp` | Boolean | 可空；default False | `app/db/models/user.py:39` | 是否启用 OTP 二次验证 |
| `otp_secret` | String | 可空；default None | `app/db/models/user.py:41` | OTP 密钥 |
| `permissions` | JSON | 可空；default dict | `app/db/models/user.py:43` | 用户权限 JSON |
| `settings` | JSON | 可空；default dict | `app/db/models/user.py:45` | 用户个性化设置 JSON |
| `notification_identity` | String(32) | NOT NULL；default `uuid4().hex` | `app/db/models/user.py:47` | 不可变通知身份；主键复用、改名或删除重建不能继承旧设备 |

#### 2.16.2 `systemconfig`（`SystemConfig`，`app/db/models/systemconfig.py:16`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/systemconfig.py:23` | 自增主键 |
| `key` | String | NOT NULL | `app/db/models/systemconfig.py:25` | 配置键；唯一索引 `ux_systemconfig_key`（`:21`） |
| `value` | JSON | 可空 | `app/db/models/systemconfig.py:27` | 配置值 |

#### 2.16.3 `subscribe`（`Subscribe`，`app/db/models/subscribe.py:46`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/subscribe.py:51` | 自增主键 |
| `activity_key` | String(32) | 可空；default `uuid4().hex` | `app/db/models/subscribe.py:53` | 不随整数主键复用的业务活动标识，完成时带入订阅历史 |
| `identity_key` | String(64) | 可空 | `app/db/models/subscribe.py:55` | 完整身份的数据库唯一仲裁键；迁移保留的旧重复记录为空；唯一索引 `uq_subscribe_identity_key`（`:164`） |
| `name` | String | NOT NULL；index | `app/db/models/subscribe.py:57` | 标题 |
| `year` | String | 可空 | `app/db/models/subscribe.py:59` | 年份 |
| `type` | String | 可空 | `app/db/models/subscribe.py:61` | 类型（电影/电视剧/音乐） |
| `search_interval` | Integer | 可空 | `app/db/models/subscribe.py:63` | 自定义定时搜索间隔（小时）；空值跟随系统 |
| `keyword` | String | 可空 | `app/db/models/subscribe.py:65` | 搜索关键字 |
| `media_source` | String | 可空；index | `app/db/models/subscribe.py:66` | 媒体数据源 |
| `media_id` | String | 可空；index | `app/db/models/subscribe.py:67` | 原生媒体 ID |
| `music_type` | String | 可空 | `app/db/models/subscribe.py:69` | 音乐实体类型：recording 单曲、album 专辑 |
| `total_tracks` | Integer | 可空 | `app/db/models/subscribe.py:71` | 专辑预期总曲目数 |
| `downloaded_tracks` | JSON | 可空 | `app/db/models/subscribe.py:73` | 已接受资源中可识别音轨的稳定键集合，跨轮次累计 |
| `season` | Integer | 可空 | `app/db/models/subscribe.py:75` | 季号 |
| `poster` | String | 可空 | `app/db/models/subscribe.py:77` | 海报 |
| `backdrop` | String | 可空 | `app/db/models/subscribe.py:79` | 背景图 |
| `vote` | Float | 可空 | `app/db/models/subscribe.py:81` | 评分 |
| `description` | String | 可空 | `app/db/models/subscribe.py:83` | 简介 |
| `filter` | String | 可空 | `app/db/models/subscribe.py:85` | 过滤规则 |
| `include` | String | 可空 | `app/db/models/subscribe.py:87` | 包含规则 |
| `exclude` | String | 可空 | `app/db/models/subscribe.py:89` | 排除规则 |
| `quality` | String | 可空 | `app/db/models/subscribe.py:91` | 质量 |
| `resolution` | String | 可空 | `app/db/models/subscribe.py:93` | 分辨率 |
| `effect` | String | 可空 | `app/db/models/subscribe.py:95` | 特效 |
| `audio_quality` | String | 可空 | `app/db/models/subscribe.py:97` | 音乐音质等级：hires/lossless/lossy，可用正则组合 |
| `audio_format` | String | 可空 | `app/db/models/subscribe.py:99` | 音频格式，可用正则组合 |
| `min_bitrate` | Integer | 可空 | `app/db/models/subscribe.py:101` | 最低码率（bps） |
| `min_bit_depth` | Integer | 可空 | `app/db/models/subscribe.py:103` | 最低位深（bit） |
| `min_sample_rate` | Integer | 可空 | `app/db/models/subscribe.py:105` | 最低采样率（Hz） |
| `total_episode` | Integer | 可空 | `app/db/models/subscribe.py:107` | 总集数 |
| `start_episode` | Integer | 可空 | `app/db/models/subscribe.py:109` | 开始集数 |
| `lack_episode` | Integer | 可空 | `app/db/models/subscribe.py:111` | 缺失集数 |
| `note` | JSON | 可空 | `app/db/models/subscribe.py:113` | 附加信息 |
| `state` | String | NOT NULL；index；default `N` | `app/db/models/subscribe.py:115` | 状态：N 新建、R 订阅中、P 待定、S 暂停（`:114`） |
| `last_search` | String | 可空 | `app/db/models/subscribe.py:117` | 最近一次主动搜索开始时间（带时区 UTC 文本） |
| `last_update` | String | 可空 | `app/db/models/subscribe.py:119` | 最后更新时间 |
| `date` | String | 可空 | `app/db/models/subscribe.py:121` | 创建时间 |
| `username` | String | 可空；index | `app/db/models/subscribe.py:123` | 订阅用户 |
| `owner_identity` | String(32) | 可空；index | `app/db/models/subscribe.py:125` | 经认证或管理员核对的账号归属 |
| `sites` | JSON | 可空；default list | `app/db/models/subscribe.py:127` | 订阅站点 |
| `downloader` | String | 可空 | `app/db/models/subscribe.py:129` | 下载器 |
| `best_version` | Integer | 可空；default 0 | `app/db/models/subscribe.py:131` | 是否洗版 |
| `best_version_full` | Integer | 可空；default 0 | `app/db/models/subscribe.py:133` | 是否只洗全集整包 |
| `current_priority` | Integer | 可空 | `app/db/models/subscribe.py:135` | 当前优先级 |
| `current_audio_format` | String | 可空 | `app/db/models/subscribe.py:137` | 当前音乐版本格式 |
| `current_bitrate` | Integer | 可空 | `app/db/models/subscribe.py:139` | 当前音乐版本码率（bps） |
| `current_bit_depth` | Integer | 可空 | `app/db/models/subscribe.py:141` | 当前音乐版本位深（bit） |
| `current_sample_rate` | Integer | 可空 | `app/db/models/subscribe.py:143` | 当前音乐版本采样率（Hz） |
| `episode_priority` | JSON | 可空 | `app/db/models/subscribe.py:145` | 洗版时已下载剧集的优先级状态，如 `{"1": 90, "2": 100}` |
| `save_path` | String | 可空 | `app/db/models/subscribe.py:147` | 保存路径 |
| `search_imdbid` | Integer | 可空；default 0 | `app/db/models/subscribe.py:149` | 是否使用 imdbid 搜索 |
| `manual_total_episode` | Integer | 可空；default 0 | `app/db/models/subscribe.py:151` | 是否手动修改过总集数 |
| `custom_words` | String | 可空 | `app/db/models/subscribe.py:153` | 自定义识别词 |
| `media_category_id` | String | 可空 | `app/db/models/subscribe.py:155` | 自定义媒体类别稳定标识 |
| `media_category` | String | 可空 | `app/db/models/subscribe.py:157` | 自定义媒体类别兼容路径快照 |
| `filter_groups` | JSON | 可空；default list | `app/db/models/subscribe.py:159` | 过滤规则组 |
| `episode_group` | String | 可空 | `app/db/models/subscribe.py:161` | 选择的剧集组 |

#### 2.16.4 `downloadhistory`（`DownloadHistory`，`app/db/models/downloadhistory.py:26`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/downloadhistory.py:31` | 自增主键 |
| `path` | String | NOT NULL；index | `app/db/models/downloadhistory.py:33` | 保存路径 |
| `type` | String | NOT NULL | `app/db/models/downloadhistory.py:35` | 类型：电影/电视剧/音乐 |
| `title` | String | NOT NULL | `app/db/models/downloadhistory.py:37` | 标题 |
| `year` | String | 可空 | `app/db/models/downloadhistory.py:39` | 年份 |
| `media_source` | String | 可空；index | `app/db/models/downloadhistory.py:40` | 媒体数据源 |
| `media_id` | String | 可空；index | `app/db/models/downloadhistory.py:41` | 原生媒体 ID |
| `music_type` | String | 可空 | `app/db/models/downloadhistory.py:43` | 音乐实体类型：recording 单曲、album 专辑 |
| `seasons` | String | 可空 | `app/db/models/downloadhistory.py:45` | 下载资源季范围文本，Sxx 格式 |
| `episodes` | String | 可空 | `app/db/models/downloadhistory.py:47` | 下载资源集范围文本，Exx 格式 |
| `image` | String | 可空 | `app/db/models/downloadhistory.py:49` | 背景图 |
| `poster` | String | 可空 | `app/db/models/downloadhistory.py:51` | 海报 |
| `downloader` | String | 可空 | `app/db/models/downloadhistory.py:53` | 下载器 |
| `download_hash` | String | 可空 | `app/db/models/downloadhistory.py:55` | 下载任务 Hash |
| `torrent_name` | String | 可空 | `app/db/models/downloadhistory.py:57` | 种子名称 |
| `torrent_description` | String | 可空 | `app/db/models/downloadhistory.py:59` | 种子描述 |
| `torrent_site` | String | 可空 | `app/db/models/downloadhistory.py:61` | 种子站点 |
| `userid` | String | 可空 | `app/db/models/downloadhistory.py:63` | 下载用户 ID |
| `username` | String | 可空 | `app/db/models/downloadhistory.py:65` | 下载用户名/插件名 |
| `owner_identity` | String(32) | 可空 | `app/db/models/downloadhistory.py:67` | 认证入口写入的账号归属；历史记录或系统下载可为空 |
| `task_reference` | String(64) | 可空；index；unique | `app/db/models/downloadhistory.py:69` | 仅内部保存的新建提交标识；复用任务时为空 |
| `channel` | String | 可空 | `app/db/models/downloadhistory.py:71` | 下载渠道 |
| `date` | String | 可空 | `app/db/models/downloadhistory.py:73` | 创建时间 |
| `note` | JSON | 可空 | `app/db/models/downloadhistory.py:75` | 附加信息 |
| `media_category_id` | String | 可空 | `app/db/models/downloadhistory.py:77` | 实际媒体类别稳定标识 |
| `media_category` | String | 可空 | `app/db/models/downloadhistory.py:79` | 实际媒体类别兼容路径快照 |
| `classification_rule_id` | String | 可空 | `app/db/models/downloadhistory.py:81` | 命中的分类规则标识 |
| `classification_policy_revision` | Integer | 可空 | `app/db/models/downloadhistory.py:83` | 执行时分类策略版本 |
| `classification_source` | String | 可空 | `app/db/models/downloadhistory.py:85` | 最终分类来源 |
| `episode_group` | String | 可空 | `app/db/models/downloadhistory.py:87` | 剧集组 |
| `custom_words` | String | 可空 | `app/db/models/downloadhistory.py:89` | 自定义识别词（整理时应用） |

#### 2.16.5 `downloadpending`（`DownloadPending`，`app/db/models/downloadpending.py:16`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/downloadpending.py:21` | 自增主键 |
| `pending_key` | String | NOT NULL；唯一索引 | `app/db/models/downloadpending.py:23` | 待确认提交稳定唯一键（并发幂等与精确删除）；`ux_downloadpending_pending_key`（`:60`） |
| `target_key` | String | NOT NULL；表级索引 | `app/db/models/downloadpending.py:25` | 媒体级目标键；`ix_downloadpending_target_key`（`:61`） |
| `type` | String | 可空 | `app/db/models/downloadpending.py:27` | 媒体类型（电影/电视剧/音乐） |
| `title` | String | 可空 | `app/db/models/downloadpending.py:29` | 识别出的标准媒体标题 |
| `year` | String | 可空 | `app/db/models/downloadpending.py:31` | 媒体发行年份 |
| `media_source` | String | 可空 | `app/db/models/downloadpending.py:33` | 标准媒体数据源 |
| `media_id` | String | 可空 | `app/db/models/downloadpending.py:34` | 标准媒体原生 ID |
| `season` | Integer | 可空 | `app/db/models/downloadpending.py:36` | 单季季号；电影、音乐或多季整包为 None |
| `episodes` | JSON | 可空 | `app/db/models/downloadpending.py:38` | 目标集号列表；整季或非剧集为 None |
| `downloader` | String | 可空 | `app/db/models/downloadpending.py:40` | 下载器名称；空字符串表示默认下载器 |
| `hashes` | JSON | 可空 | `app/db/models/downloadpending.py:42` | 种子解析出的已知小写 v1/v2 哈希列表 |
| `torrent_name` | String | 可空 | `app/db/models/downloadpending.py:44` | 种子原始标题 |
| `source` | String | 可空 | `app/db/models/downloadpending.py:46` | 触发提交的业务来源 |
| `subscription_id` | Integer | 可空；表级索引 | `app/db/models/downloadpending.py:48` | 关联订阅主键；非订阅来源为 None；`ix_downloadpending_subscription_id`（`:62`） |
| `payload` | JSON | 可空 | `app/db/models/downloadpending.py:50` | 核对转正结算所需的脱敏快照（不含 Cookie、Passkey 或签名下载链接） |
| `submitted_at` | String | NOT NULL | `app/db/models/downloadpending.py:52` | 首次进入待确认状态的时间文本 |
| `last_checked_at` | String | 可空 | `app/db/models/downloadpending.py:54` | 最近一次核对下载器的时间文本 |
| `expires_at` | String | NOT NULL；表级索引 | `app/db/models/downloadpending.py:56` | 保护窗口截止时间文本；`ix_downloadpending_expires_at`（`:63`） |

#### 2.16.6 `transferhistory`（`TransferHistory`，`app/db/models/transferhistory.py:45`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/transferhistory.py:49` | 自增主键 |
| `transfer_task_id` | String(64) | 可空；唯一索引 | `app/db/models/transferhistory.py:51` | 失败 pending 当前映射使用的稳定整理任务标识；`ux_transferhistory_transfer_task_id`（`:148-152`） |
| `transfer_settlement_revision` | Integer | 可空 | `app/db/models/transferhistory.py:53` | 失败 pending 当前映射对应的结算版本 |
| `origin` | String(16) | 可空 | `app/db/models/transferhistory.py:55` | `external` 表示外部登记；旧记录未记录来源 |
| `registration` | JSON | 可空 | `app/db/models/transferhistory.py:57` | 外部整理登记的操作者、时间与核验证据 |
| `src` | String | 可空；index | `app/db/models/transferhistory.py:59` | 源路径 |
| `src_storage` | String | NOT NULL；default `local` | `app/db/models/transferhistory.py:61` | 源存储；与 `src` 组成唯一索引 `ux_transferhistory_src_storage`（`:147`） |
| `src_fileitem` | JSON | 可空；default dict | `app/db/models/transferhistory.py:63` | 源文件项 |
| `dest` | String | 可空 | `app/db/models/transferhistory.py:65` | 目标路径 |
| `dest_storage` | String | 可空 | `app/db/models/transferhistory.py:67` | 目标存储 |
| `dest_fileitem` | JSON | 可空；default dict | `app/db/models/transferhistory.py:69` | 目标文件项 |
| `mode` | String | 可空 | `app/db/models/transferhistory.py:71` | 转移模式 move/copy/link 等 |
| `type` | String | 可空 | `app/db/models/transferhistory.py:73` | 类型：电影/电视剧（源码注释） |
| `media_category_id` | String | 可空 | `app/db/models/transferhistory.py:75` | 实际媒体类别稳定标识 |
| `category` | String | 可空 | `app/db/models/transferhistory.py:77` | 实际媒体类别兼容路径快照 |
| `classification_rule_id` | String | 可空 | `app/db/models/transferhistory.py:79` | 命中的分类规则标识 |
| `classification_policy_revision` | Integer | 可空 | `app/db/models/transferhistory.py:81` | 执行时分类策略版本 |
| `classification_source` | String | 可空 | `app/db/models/transferhistory.py:83` | 最终分类来源 |
| `title` | String | 可空；index | `app/db/models/transferhistory.py:85` | 标题 |
| `year` | String | 可空 | `app/db/models/transferhistory.py:87` | 年份 |
| `media_source` | String | 可空；index | `app/db/models/transferhistory.py:89` | 媒体数据源 |
| `media_id` | String | 可空；index | `app/db/models/transferhistory.py:90` | 原生媒体 ID |
| `music_type` | String | 可空 | `app/db/models/transferhistory.py:92` | 音乐实体类型：recording/album |
| `total_tracks` | Integer | 可空 | `app/db/models/transferhistory.py:94` | 专辑预期总曲目数 |
| `audio_format` | String | 可空 | `app/db/models/transferhistory.py:96` | 实际音频格式 |
| `audio_lossless` | Boolean | 可空 | `app/db/models/transferhistory.py:98` | 是否无损音频 |
| `bit_depth` | Integer | 可空 | `app/db/models/transferhistory.py:100` | 实际位深（bit） |
| `sample_rate` | Integer | 可空 | `app/db/models/transferhistory.py:102` | 实际采样率（Hz） |
| `bitrate` | Integer | 可空 | `app/db/models/transferhistory.py:104` | 实际码率（bps） |
| `seasons` | String | 可空 | `app/db/models/transferhistory.py:106` | 已整理媒体季范围文本（Sxx） |
| `episodes` | String | 可空 | `app/db/models/transferhistory.py:108` | 已整理媒体集范围文本（Exx） |
| `image` | String | 可空 | `app/db/models/transferhistory.py:110` | 海报 |
| `downloader` | String | 可空 | `app/db/models/transferhistory.py:112` | 下载器 |
| `download_hash` | String | 可空；index | `app/db/models/transferhistory.py:114` | 下载器 hash |
| `status` | Boolean | 可空；default True | `app/db/models/transferhistory.py:116` | 转移成功状态 |
| `errmsg` | String | 可空 | `app/db/models/transferhistory.py:118` | 转移失败信息 |
| `retry_count` | Integer | 可空 | `app/db/models/transferhistory.py:120` | 连续失败次数 |
| `auto_paused` | Boolean | NOT NULL；default False；server_default false() | `app/db/models/transferhistory.py:121` | 自动暂停状态，跨进程保留自动整理的终态 |
| `failure_stage` | String | 可空 | `app/db/models/transferhistory.py:123` | 失败阶段 |
| `recovery_action` | String | 可空 | `app/db/models/transferhistory.py:124` | 恢复动作 |
| `cleanup_status` | String | 可空 | `app/db/models/transferhistory.py:125` | 下载器清理状态 |
| `cleanup_error` | String | 可空 | `app/db/models/transferhistory.py:126` | 清理错误信息 |
| `date` | String | 可空 | `app/db/models/transferhistory.py:128` | 时间 |
| `files` | JSON | 可空；default list | `app/db/models/transferhistory.py:130` | 文件清单 |
| `episode_group` | String | 可空 | `app/db/models/transferhistory.py:132` | 剧集组 |
| `episode_format` | String | 可空 | `app/db/models/transferhistory.py:134` | 手动整理使用的集数定位模板 |
| `episode_detail` | String | 可空 | `app/db/models/transferhistory.py:136` | 手动整理指定的集数 |
| `episode_offset` | String | 可空 | `app/db/models/transferhistory.py:138` | 手动整理使用的集数偏移表达式 |
| `episode_part` | String | 可空 | `app/db/models/transferhistory.py:140` | 手动整理指定的分段标识 |

#### 2.16.7 `transferpending`（`TransferPending`，`app/db/models/transferpending.py:45`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/transferpending.py:60` | 自增主键 |
| `task_id` | String(64) | NOT NULL；default `uuid4().hex`；唯一约束 | `app/db/models/transferpending.py:62` | 稳定任务标识；`uq_transferpending_task_id`（`:171`） |
| `storage` | String | NOT NULL | `app/db/models/transferpending.py:66` | 存储 |
| `src_path` | String | NOT NULL | `app/db/models/transferpending.py:68` | 源文件路径；与 `storage` 组成唯一索引 `ux_transferpending_storage_path`（`:147`） |
| `created_at` | String | 可空 | `app/db/models/transferpending.py:70` | 登记时间 |
| `state` | String(32) | NOT NULL；default `accepted` | `app/db/models/transferpending.py:72` | 持久状态 |
| `updated_at` | String(40) | NOT NULL；default 本地时间文本 | `app/db/models/transferpending.py:74` | 最后更新时间 |
| `last_error` | Text | 可空 | `app/db/models/transferpending.py:79` | 最近一次入队失败原因 |
| `input_version` | Integer | NOT NULL；default 1 | `app/db/models/transferpending.py:81` | 规划输入格式版本 |
| `planning_input` | JSON | NOT NULL | `app/db/models/transferpending.py:83` | 版本化规划输入 |
| `input_fingerprint` | String(64) | NOT NULL | `app/db/models/transferpending.py:87` | 规划输入规范 JSON 的 SHA-256 指纹 |
| `checkpoint_version` | Integer | 可空 | `app/db/models/transferpending.py:91` | 完整计划格式版本，尚未规划时为空 |
| `checkpoint_payload` | JSON | 可空 | `app/db/models/transferpending.py:93` | 完整有序计划 JSON，尚未规划时为空 |
| `planned_at` | String(40) | 可空 | `app/db/models/transferpending.py:95` | 规划完成时间 |
| `lease_owner` | String(128) | 可空 | `app/db/models/transferpending.py:97` | 当前租约拥有者 |
| `lease_token` | String(64) | 可空 | `app/db/models/transferpending.py:99` | 当前租约的唯一防陈旧令牌 |
| `lease_expires_at` | String(40) | 可空 | `app/db/models/transferpending.py:101` | 当前租约 UTC 到期时间 |
| `heartbeat_at` | String(40) | 可空 | `app/db/models/transferpending.py:103` | 最近一次成功 claim 或 heartbeat 的 UTC 时间 |
| `attempt_count` | Integer | NOT NULL；default 0 | `app/db/models/transferpending.py:105` | 真正取得新 token 的累计次数 |
| `execution_state` | String(32) | NOT NULL；default `not_started` | `app/db/models/transferpending.py:107` | 与规划状态正交的执行状态 |
| `execution_version` | Integer | 可空 | `app/db/models/transferpending.py:111` | 聚合执行检查点格式版本 |
| `execution_payload` | JSON | 可空 | `app/db/models/transferpending.py:113` | 可独立重放终态结算的聚合执行结果 |
| `execution_fingerprint` | String(64) | 可空 | `app/db/models/transferpending.py:115` | 聚合执行结果规范 JSON 的 SHA-256 指纹 |
| `retry_generation` | Integer | NOT NULL；default 0 | `app/db/models/transferpending.py:117` | 每次进入 retry_wait 都递增的调度世代 |
| `retry_count` | Integer | NOT NULL；default 0 | `app/db/models/transferpending.py:119` | 已持久提交的步骤重试次数 |
| `retry_due_at` | String(40) | 可空 | `app/db/models/transferpending.py:121` | 下一次允许 claim 的 UTC 时间 |
| `retry_requested_by` | String(128) | 可空 | `app/db/models/transferpending.py:123` | 最近一次终态失败重试请求身份 |
| `retry_reason` | Text | 可空 | `app/db/models/transferpending.py:125` | 最近一次终态失败重试请求原因 |
| `manual_identity_authorization` | JSON | 可空 | `app/db/models/transferpending.py:127` | 当前待消费的人工身份修正授权；每个任务最多保存一份 |
| `settlement_revision` | Integer | NOT NULL；default 0 | `app/db/models/transferpending.py:129` | 已完成终态结算的单调版本 |
| `terminal_history_id` | Integer | 可空 | `app/db/models/transferpending.py:131` | 失败终态保留的整理历史标识 |
| `manual_review_revision` | Integer | NOT NULL；default 0 | `app/db/models/transferpending.py:133` | 人工判定的单调审计版本 |
| `reviewed_at` | String(40) | 可空 | `app/db/models/transferpending.py:137` | 最近一次人工判定时间 |
| `reviewed_by` | String(128) | 可空 | `app/db/models/transferpending.py:139` | 最近一次人工判定操作者 |
| `review_reason` | Text | 可空 | `app/db/models/transferpending.py:141` | 最近一次人工判定原因 |
| `review_decision` | String(32) | 可空 | `app/db/models/transferpending.py:143` | 最近一次人工判定结论 |

#### 2.16.8 `mediaserveritem`（`MediaServerItem`，`app/db/models/mediaserver.py:20`）

| 字段 | 类型 | 可空/默认 | 源码 | 说明 |
|---|---|---|---|---|
| `id` | Integer（`get_id_column()`） | 主键 | `app/db/models/mediaserver.py:24` | 自增主键 |
| `server` | String | 可空 | `app/db/models/mediaserver.py:26` | 服务器类型 |
| `library` | String | 可空 | `app/db/models/mediaserver.py:28` | 媒体库 ID |
| `item_id` | String | 可空；index | `app/db/models/mediaserver.py:30` | 媒体服务器分配的条目标识 |
| `item_type` | String | 可空 | `app/db/models/mediaserver.py:32` | 条目类型 |
| `title` | String | 可空；index | `app/db/models/mediaserver.py:34` | 标题 |
| `title_initial` | String(1) | 可空 | `app/db/models/mediaserver.py:36` | 同步时预生成的浏览首字母 |
| `original_title` | String | 可空 | `app/db/models/mediaserver.py:38` | 原标题 |
| `year` | String | 可空 | `app/db/models/mediaserver.py:40` | 年份 |
| `media_source` | String | 可空；index | `app/db/models/mediaserver.py:42` | 媒体数据源 |
| `media_id` | String | 可空；index | `app/db/models/mediaserver.py:43` | 原生媒体 ID |
| `path` | String | 可空 | `app/db/models/mediaserver.py:45` | 路径 |
| `seasoninfo` | JSON | 可空；default dict | `app/db/models/mediaserver.py:47` | 季集信息 |
| `note` | JSON | 可空 | `app/db/models/mediaserver.py:49` | 备注 |
| `lst_mod_date` | String | 可空；default 本地时间文本 | `app/db/models/mediaserver.py:51` | 同步时间 |

### 2.17 数据表计数与核对

- 模型文件：42 个（39 个实体模块 + `__init__.py` + `_constraints.py` + `_identity.py`）。
- 直接继承 `Base` 的模型类：**46**；对应表：**46**（46 个表名唯一）。
- 显式 `__tablename__`：4 个（`channelauthorization`、`channelbinding`、`channelinboundreceipt`、`channelruletaskgrant`，`app/db/models/authorization.py:16,53,68,78`）；其余 42 个由 `Base.__tablename__` 派生（`app/db/base.py:180-182`）。
- `get_id_column()` 主键：42 张表；显式字符串主键：4 张表。
- `_MODEL_EXPORTS` 导出名：39 个（`app/db/models/__init__.py:10-80`）；`load_all_models()` 额外显式导入 3 个模块：`authorization`、`webpush`、`downloadtask`（`app/db/models/__init__.py:87-89`）；未导出的 `LocalLibraryRevision` 位于 `app/db/models/mediaserver.py:285`。39 + 4 + 1 + 1 + 1 = 46。
- 物理外键：8 个（`app/db/models` 下 `ForeignKey` 出现 8 次，见 2.1）。
- `media_identity_constraint` 检查约束：7 处（见 2.1）。
- 其他 `CheckConstraint`：3 条（`agentinvocation` 1 条、`pluginidentity` 2 条）。
- `UniqueConstraint`：16 张表共 19 条（`mcpkey` 1、`mediaserverfavorite` 1、`musicartistalias` 1、`outbox` 1、`pluginidentity` 1、`plugininstallation` 1、`plugininstance` 1、`searchsession` 1、`subscriptionsearch` 4、`transferexecutionstep` 2、`transferpending` 1、`transfersettlementreceipt` 1、`userconfig` 1、`widget` 2）；列级 `unique=True` 5 处（`task_reference`、`credential_id`、`library`、`endpoint_digest`、`event_id`）；其余唯一索引见各表 `__table_args__`。

## 3. 核心事件总线清单

> 事件枚举定义在 `app/schemas/types.py`；运行时事件对象与总线在 `app/runtime/events.py`；载荷模型在 `app/schemas/event.py`；事件契约在 `app/runtime/event/contracts.py`。以下成员计数均由 AST 静态核对。

### 3.1 EventType（异步广播事件）

源码枚举 `class EventType(Enum)`（`app/schemas/types.py:260`），上方注释为“异步广播事件”（`app/schemas/types.py:259`）。共 **35** 个成员。中文名取自 `EVENT_TYPE_NAMES`（`app/schemas/types.py:338-374`）；“说明/注释”取自成员上方源码注释；“载荷模型”取自 `_PAYLOAD_MODELS`（`app/runtime/event/contracts.py:119-181`，括号内为 contracts.py 行号）。

| 成员名（types.py 行号） | 事件值 | 中文名（EVENT_TYPE_NAMES） | 说明/注释（types.py） | 载荷模型（contracts.py） |
|---|---|---|---|---|
| `PluginReload`（`app/schemas/types.py:266`） | `plugin.reload` | 插件重载 | 插件需要重载 | `PluginReloadEventData`（`:121`） |
| `PluginAction`（`app/schemas/types.py:268`） | `plugin.action` | 触发插件动作 | 触发插件动作 | `PluginActionEventData`（`:122`） |
| `PluginTriggered`（`app/schemas/types.py:270`） | `plugin.triggered` | 触发插件事件 | 插件触发事件 | `PluginTriggeredEventData`（`:123`） |
| `CommandExcute`（`app/schemas/types.py:272`） | `command.excute` | 执行命令 | 执行命令 | `CommandExecuteEventData`（`:124`） |
| `SiteDeleted`（`app/schemas/types.py:274`） | `site.deleted` | 站点已删除 | 站点已删除 | `SiteEventData`（`:125`） |
| `SiteUpdated`（`app/schemas/types.py:276`） | `site.updated` | 站点已更新 | 站点已更新 | `SiteEventData`（`:126`） |
| `SiteRefreshed`（`app/schemas/types.py:278`） | `site.refreshed` | 站点已刷新 | 站点已刷新 | `SiteEventData`（`:127`） |
| `TransferComplete`（`app/schemas/types.py:280`） | `transfer.complete` | 整理完成 | 媒体文件整理完成 | `TransferResultContractData`（`:133`） |
| `TransferFailed`（`app/schemas/types.py:282`） | `transfer.failed` | 整理失败 | 媒体文件整理失败 | `TransferResultContractData`（`:134`） |
| `SubtitleTransferComplete`（`app/schemas/types.py:284`） | `transfer.subtitle.complete` | 字幕整理完成 | 字幕整理完成 | `TransferResultContractData`（`:135`） |
| `SubtitleTransferFailed`（`app/schemas/types.py:286`） | `transfer.subtitle.failed` | 字幕整理失败 | 字幕整理失败 | `TransferResultContractData`（`:136`） |
| `AudioTransferComplete`（`app/schemas/types.py:288`） | `transfer.audio.complete` | 音频整理完成 | 音频文件整理完成 | `TransferResultContractData`（`:137`） |
| `AudioTransferFailed`（`app/schemas/types.py:290`） | `transfer.audio.failed` | 音频整理失败 | 音频文件整理失败 | `TransferResultContractData`（`:138`） |
| `DownloadAdded`（`app/schemas/types.py:292`） | `download.added` | 添加下载 | 下载已添加 | `DownloadAddedContractData`（`:132`） |
| `HistoryDeleted`（`app/schemas/types.py:294`） | `history.deleted` | 删除历史记录 | 删除历史记录 | `HistoryDeletedEventData`（`:139`） |
| `DownloadFileDeleted`（`app/schemas/types.py:296`） | `downloadfile.deleted` | 删除下载源文件 | 删除下载源文件 | `DownloadFileDeletedEventData`（`:140`） |
| `DownloadDeleted`（`app/schemas/types.py:298`） | `download.deleted` | 删除下载任务 | 删除下载任务 | `DownloadDeletedEventData`（`:141`） |
| `UserMessage`（`app/schemas/types.py:300`） | `user.message` | 收到用户消息 | 收到用户外来消息 | `UserMessageEventData`（`:142`） |
| `WebhookMessage`（`app/schemas/types.py:302`） | `webhook.message` | 收到Webhook消息 | 收到Webhook消息 | `WebhookEventInfo`（`:143`，定义在 `app/schemas/mediaserver.py`） |
| `NoticeMessage`（`app/schemas/types.py:304`） | `notice.message` | 发送消息通知 | 发送消息通知 | `NoticeMessageEventData`（`:144`） |
| `NotificationPrepared`（`app/schemas/types.py:306`） | `notification.prepared` | 通知已准备 | 通知预处理、接管、取消或排队 | `NotificationEventData`（`:145`） |
| `NotificationSent`（`app/schemas/types.py:308`） | `notification.sent` | 通知投递完成 | 通知投递尝试完成 | `NotificationEventData`（`:146`） |
| `ChannelAuthorizationRequested`（`app/schemas/types.py:310`） | `channel.authorization.requested` | 渠道授权申请 | 渠道授权申请已登记或复用 | `ChannelAuthorizationEventData`（`:147`） |
| `ChannelAuthorizationChanged`（`app/schemas/types.py:312`） | `channel.authorization.changed` | 渠道授权变更 | 渠道授权状态或权限已变更 | `ChannelAuthorizationEventData`（`:148`） |
| `SubscribeAdded`（`app/schemas/types.py:314`） | `subscribe.added` | 添加订阅 | 订阅已添加 | `SubscribeAddedEventData`（`:129`） |
| `SubscribeModified`（`app/schemas/types.py:316`） | `subscribe.modified` | 订阅已调整 | 订阅已调整 | `SubscribeModifiedEventData`（`:131`） |
| `SubscribeDeleted`（`app/schemas/types.py:318`） | `subscribe.deleted` | 订阅已删除 | 订阅已删除 | `SubscribeDeletedEventData`（`:130`） |
| `SubscribeComplete`（`app/schemas/types.py:320`） | `subscribe.complete` | 订阅已完成 | 订阅已完成 | `SubscribeCompleteEventData`（`:149`） |
| `SystemError`（`app/schemas/types.py:322`） | `system.error` | 系统错误 | 系统错误 | `SystemErrorEventData`（`:150`） |
| `MetadataScrape`（`app/schemas/types.py:324`） | `metadata.scrape` | 刮削元数据 | 刮削元数据 | `MetadataScrapeContractData`（`:151`） |
| `ModuleReload`（`app/schemas/types.py:326`） | `module.reload` | 模块重载 | 模块需要重载 | `EmptyEventData`（`:152`） |
| `ConfigChanged`（`app/schemas/types.py:328`） | `config.updated` | 配置项更新 | 配置项更新 | `ConfigChangeEventData`（`:120`） |
| `MessageAction`（`app/schemas/types.py:330`） | `message.action` | 消息交互动作 | 消息交互动作 | `MessageActionEventData`（`:153`） |
| `WorkflowExecute`（`app/schemas/types.py:332`） | `workflow.execute` | 执行工作流 | 执行工作流 | `WorkflowExecuteEventData`（`:154`） |
| `AgentTokensUsage`（`app/schemas/types.py:334`） | `agent.tokens.usage` | Agent Tokens 用量 | Agent Tokens 用量 | `AgentTokensUsageEventData`（`:128`） |

> 注：成员名 `CommandExcute` 与事件值 `command.excute` 的拼写保持源码原样（`app/schemas/types.py:272`）；对应载荷模型名为 `CommandExecuteEventData`（`app/runtime/event/contracts.py:124`）。

### 3.2 ChainEventType（同步链式事件）

源码枚举 `class ChainEventType(Enum)`（`app/schemas/types.py:378`），上方注释为“同步链式事件”（`app/schemas/types.py:377`）。共 **26** 个成员，止于 `SubscribeCompletionCheck`（`app/schemas/types.py:434`）。源码**没有**为 ChainEventType 提供类似 `EVENT_TYPE_NAMES` 的中文名翻译字典（全仓 `grep EVENT_TYPE_NAMES` 仅命中 `app/schemas/types.py:338` 与 `app/api/endpoints/workflow.py` 的导入/使用）；下表“说明/注释”直接取成员上方源码注释。

| 成员名（types.py 行号） | 事件值 | 说明/注释（types.py） | 载荷模型（contracts.py） |
|---|---|---|---|
| `PluginDataReset`（`app/schemas/types.py:384`） | `plugin.data.reset` | 插件数据重置前 | `PluginDataResetEventData`（`:155`） |
| `NameRecognize`（`app/schemas/types.py:386`） | `name.recognize` | 名称识别 | `NameRecognizeEventData`（`:175`） |
| `MusicNameRecognize`（`app/schemas/types.py:388`） | `music.name.recognize` | 音乐名称识别：插件辅助解析音乐标题中的曲名、艺术家、专辑、年份要素 | `MusicNameRecognizeEventData`（`:176`） |
| `MediaRecognize`（`app/schemas/types.py:390`） | `media.recognize` | 媒体识别：原生识别未取得远端身份时，插件按已知要素匹配补充电影、电视剧媒体信息 | `MediaRecognizeEventData`（`:177`） |
| `MusicMediaRecognize`（`app/schemas/types.py:392`） | `music.media.recognize` | 音乐媒体识别：原生识别未取得远端身份时，插件按已知要素匹配补充音乐媒体信息 | `MusicMediaRecognizeEventData`（`:178`） |
| `MusicIdentityResolve`（`app/schemas/types.py:394`） | `music.identity.resolve` | 音乐身份解析：无手选/下载身份时，插件可提供 MusicBrainz 发行身份，宿主据此做原生逐曲对位 | `MusicIdentityResolveEventData`（`:179`） |
| `AuthVerification`（`app/schemas/types.py:396`） | `auth.verification` | 认证验证 | `AuthCredentials`（`:156`） |
| `AuthIntercept`（`app/schemas/types.py:398`） | `auth.intercept` | 认证拦截 | `AuthInterceptCredentials`（`:157`） |
| `NotificationIntercept`（`app/schemas/types.py:400`） | `notification.intercept` | 通知发送前拦截 | `NotificationInterceptEventData`（`:158`） |
| `ChannelAuthorizationIntercept`（`app/schemas/types.py:402`） | `channel.authorization.intercept` | 渠道申请、批准或增权前拦截 | `ChannelAuthorizationInterceptEventData`（`:159`） |
| `CommandRegister`（`app/schemas/types.py:404`） | `command.register` | 命令注册 | `CommandRegisterEventData`（`:160`） |
| `TransferRename`（`app/schemas/types.py:406`） | `transfer.rename` | 整理重命名 | `TransferRenameEventData`（`:161`） |
| `TransferRenameBuild`（`app/schemas/types.py:408`） | `transfer.rename.build` | 整理重命名上下文构建 | `TransferRenameBuildEventData`（`:162`） |
| `TransferIntercept`（`app/schemas/types.py:410`） | `transfer.intercept` | 整理拦截 | `TransferInterceptEventData`（`:163`） |
| `TransferOverwriteCheck`（`app/schemas/types.py:412`） | `transfer.overwrite.check` | 整理覆盖检查 | `TransferOverwriteCheckEventData`（`:164`） |
| `ResourceSelection`（`app/schemas/types.py:414`） | `resource.selection` | 资源选择 | `ResourceSelectionContractData`（`:165`；另有输入/输出模型 `:199`、`:206`） |
| `ResourceDownload`（`app/schemas/types.py:416`） | `resource.download` | 资源下载 | `ResourceDownloadContractData`（`:166`；另有输入/输出模型 `:200`、`:207`） |
| `ResourceSubmit`（`app/schemas/types.py:418`） | `resource.submit` | 资源提交下载器前 | `ResourceSubmitContractData`（`:167`；另有输入/输出模型 `:201`、`:208`） |
| `DiscoverSource`（`app/schemas/types.py:420`） | `discover.source` | 探索数据源 | `DiscoverSourceEventData`（`:168`） |
| `MediaRecognizeConvert`（`app/schemas/types.py:422`） | `media.recognize.convert` | 媒体识别转换 | `MediaRecognizeConvertEventData`（`:169`） |
| `RecommendSource`（`app/schemas/types.py:424`） | `recommend.source` | 推荐数据源 | `RecommendSourceEventData`（`:170`） |
| `WorkflowExecution`（`app/schemas/types.py:426`） | `workflow.execution` | 工作流执行 | `ActionContext`（`:180`，定义在 `app/schemas/workflow.py`） |
| `StorageOperSelection`（`app/schemas/types.py:428`） | `storage.operation` | 存储操作选择 | `StorageOperSelectionEventData`（`:171`） |
| `AgentLLMProvider`（`app/schemas/types.py:430`） | `agent.llm.provider` | Agent LLM 供应商选择 | `AgentLLMProviderEventData`（`:172`） |
| `SubscribeEpisodesRefresh`（`app/schemas/types.py:432`） | `subscribe.episodes.refresh` | 订阅总集数刷新 | `SubscribeEpisodesRefreshEventData`（`:173`） |
| `SubscribeCompletionCheck`（`app/schemas/types.py:434`） | `subscribe.completion.check` | 订阅完成检查 | `SubscribeCompletionCheckContractData`（`:174`；另有输入/输出模型 `:202`、`:209`） |

### 3.3 事件总线机制与 payload 契约

**A. 载荷模型（`app/schemas/event.py`）**

- `Event`（Pydantic 模型，`app/schemas/event.py:106-113`）：`event_type: str`、`event_data: Optional[dict[str, Any]]`、`priority: Optional[int]`。这是事件数据的序列化模型，区别于运行时 `app/runtime/events.py:74` 的 `Event` 类。
- 基类：`BaseEventData`（`from_attributes=True`、`arbitrary_types_allowed=True`，`app/schemas/event.py:116-121`）；`ExtensibleEventData` 允许第三方插件附加字段（`extra="allow"`，`:124-129`）；`EmptyEventData` 是无固定字段的扩展载荷（`:132-135`）；`ChainEventData` 是链式事件载荷基类（`:544-549`）。
- 具体事件载荷模型按事件命名，例如 `PluginReloadEventData`（`:138`）、`UserMessageEventData`（`:285`）、`NotificationEventData`（`:311`）、`SystemErrorEventData`（`:407`）、`DownloadAddedContractData`（`:709`）、`TransferResultContractData`（`:730`）、`AgentTokensUsageEventData`（`:829`）。`app/schemas/event.py` 共 74 个顶层类（含基类、快照辅助类与各事件载荷模型，AST 统计）。
- 枚举到载荷模型的映射集中在 `_PAYLOAD_MODELS`（`app/runtime/event/contracts.py:119-181`）：35 个 EventType + 26 个 ChainEventType = **61 条**，全部枚举成员均有登记（AST 核对无遗漏）。其中 `WebhookMessage → WebhookEventInfo`（`:143`，模型定义在 `app/schemas/mediaserver.py`）、`WorkflowExecution → ActionContext`（`:180`，模型定义在 `app/schemas/workflow.py`）复用其他模块的模型。
- 4 个链式事件另有独立输入/输出模型：`ResourceSelection`、`ResourceDownload`、`ResourceSubmit`、`SubscribeCompletionCheck`（`_INPUT_MODELS` `:198-203`，`_OUTPUT_MODELS` `:205-210`）。

**B. 事件契约（`app/runtime/event/contracts.py`）**

- `EventContract`（frozen dataclass，`:80-116`）字段：`event_name`、`payload_model`、`payload_contract`、`mode`、`visibility`、`delivery`、`error_behavior`、`ordering`、`input_model`、`output_model`、`schema_version`（默认 1）、`payload_mode`、`validation_mode`、`sensitive_fields`、`legacy_reason`。
- 枚举语义：`EventDelivery` 的 `EPHEMERAL` 为进程内即时交付、不保证重启后重放，`DURABLE_REQUIRED` 为发布前要求由持久化发件箱保障交付（`:19-27`）；`EventVisibility` 的 `HOST_ONLY`/`PLUGIN_PUBLIC`/`TARGET_PLUGIN`（`:30-40`）；`EventErrorBehavior` 的 `ISOLATE`/`STOP_CHAIN`/`NOTIFY`（`:43-53`）；`EventPayloadMode` 的 `RUNTIME`/`SNAPSHOT`/`EXTENSION`（`:56-66`）；`EventValidationMode` 的 `DIAGNOSTIC`/`STRICT`（`:69-77`）。
- `_build_contract`（`:240-280`）为每个枚举成员生成契约：`mode` 为 `chain`（ChainEventType）或 `broadcast`（EventType）；`ordering` 为 `priority_serial`（链式）或 `priority_queue`（广播）；`error_behavior` 链式为 `STOP_CHAIN`、广播为 `NOTIFY`（`:262-265`）；`visibility` 默认 `PLUGIN_PUBLIC`，`_TARGET_PLUGIN` 2 个（`PluginAction`、`PluginTriggered`，`:225`），`_HOST_ONLY` 3 个（`SystemError`、`ConfigChanged`、`ModuleReload`，`:226`）；`delivery` 默认 `EPHEMERAL`，`_DURABLE_REQUIRED` 11 个（`SubscribeAdded`/`SubscribeModified`/`SubscribeDeleted`/`SubscribeComplete`、`DownloadAdded`、`TransferComplete`/`TransferFailed`、`SubtitleTransferComplete`/`SubtitleTransferFailed`、`AudioTransferComplete`/`AudioTransferFailed`，`:212-224`）；`payload_mode` 默认 `RUNTIME`，`_SNAPSHOT_EVENTS` 12 个（`DownloadAdded`、`TransferComplete`/`TransferFailed`、`SubtitleTransferComplete`/`SubtitleTransferFailed`、`AudioTransferComplete`/`AudioTransferFailed`、`MetadataScrape`、`ResourceSelection`/`ResourceDownload`/`ResourceSubmit`、`SubscribeCompletionCheck`，`:183-196`）；`validation_mode` 固定为 `DIAGNOSTIC`（`:273`）；`sensitive_fields` 有 9 组（`:227-237`，如 `AuthVerification` 的 `password`/`token`/`mfa_code`、`AgentLLMProvider` 的 `api_key`、通知事件的 `title`/`text` 等）。
- 当前 61 个枚举成员全部登记了 `payload_model`，因此 `payload_contract` 取模型类名（`:254`），`legacy_reason` 均为 `None`（`:275-279`）。`EVENT_CONTRACTS` 对两类枚举全量构建（`:283-291`）。`normalize_event_type` 把已知字符串恢复为枚举、未知字符串原样保留（`:294-307`）；`get_event_contract` 只接受已登记枚举（`:310-319`）；`validate_event_payload` 对宿主枚举之外的动态插件字符串事件直接返回空问题列表（`:345-347`）。
- 校验是诊断性的：契约 `validation_mode` 固定 `DIAGNOSTIC`（`:273`）；`Event.__init__` 在 payload 与登记契约不一致时只记录 warning，并保留旧 payload 继续投递（`app/runtime/events.py:91-98`）。

**C. 运行时 `Event` 与快照（`app/runtime/events.py`、`app/runtime/event/snapshot.py`）**

- 运行时 `Event`（`app/runtime/events.py:74-140`）：构造时先 `normalize_event_type`，再 `validate_event_payload`（`:91-98`）；对象保存 `event_id`（uuid4）、`event_type`、`event_data`、`priority`（默认 `DEFAULT_EVENT_PRIORITY`）、`correlation_id`（`:99-107`）；`priority` 越小越优先（`__lt__`，`:125-130`）。
- `Event.snapshot()` 返回 `EventPayloadSnapshot`（`app/runtime/events.py:117-123`）。`snapshot_event_data` 按契约把原始载荷解析为 `payload`/`input`/`output` 三个独立模型快照，不修改原始 `event_data`（`app/runtime/event/snapshot.py:83-140`）；未知事件返回 `known=False` 并保留 `raw`（`:90-104`）。`EventPayloadSnapshot.valid` 要求事件已登记且无校验错误（`:48-55`）。

**D. 发布、订阅与派发**

- `EventManager` 是单例（`metaclass=Singleton`，`app/runtime/events.py:143`），模块级实例为 `eventmanager = EventManager()`（`:1030`）；模块热重载时把旧实例登记回新单例键（`:1025-1029`）。`start()` 启动广播消费者线程（`:243-262`）。
- 发布入口：`send_event(etype, data, priority)`（`:595-613`）按类型分流——`EventType` 进入广播路径并返回 `None`；`ChainEventType` 进入链式路径并返回处理后的 `Event`（无启用处理器时返回 `None`，`:790-804`）。`async_send_event` 是对应异步入口（`:695-714`）。`send_event_strict`/`async_send_event_strict` 同步等待指定或全部广播处理器完成，供 durable 消息结算（`:630-678`）；`broadcast_handler_ids` 返回已启用广播处理器稳定标识快照，供持久投递冻结接收方（`:615-628`）；`check` 查询某事件是否存在启用处理器（`:586-593`）。
- 订阅入口：`add_event_listener`/`remove_event_listener`（`:716-734`）、`disable_event_handler`/`enable_event_handler`（`:736-750`）、装饰器 `register(etype, priority)`（`:987-1020`，支持单个成员、成员列表或整个枚举类）。链式处理器在 `EventRegistry.add` 中按优先级稳定排序（`app/runtime/event/registry.py:107-134`）；`chain_snapshot`/`broadcast_snapshot` 在派发时冻结订阅快照（`:202-218`）。
- 链式派发：`EventDispatcher.dispatch_chain` 按冻结的启用处理器快照、按优先级逐个调用，传入同一个 `Event`（`app/runtime/event/dispatch.py:144-157`）；`async_dispatch_chain` 为异步版本（`:159-172`）。广播派发：`dispatch_broadcast` 对每个处理器复制/隔离载荷，异步处理器提交到主事件循环，同步处理器提交线程池；`MessageAction` 可按 `__mp_target_plugin_id` 定向插件并剥离该内部键（`:174-213`）。广播触发把事件放入优先级队列（`app/runtime/events.py:806-834`）；链式触发走同步/异步派发（`:790-804`）。
- 宿主与插件使用：`ChainBase` 从运行时上下文取得 `self.eventmanager`（`app/chain/base.py:62-66`）；宿主用 `@eventmanager.register(EventType.TransferComplete)` 注册（`app/chain/subscribe/facade.py:119`），用 `self.eventmanager.send_event(EventType.TransferComplete, payload)` 发布广播（`app/chain/transfer/settlement.py:403`），用 `self.eventmanager.send_event(etype=ChainEventType.AuthVerification, data=credentials)` 发布链式事件并读取返回值（`app/chain/user.py:170`）。SDK 公开 `eventmanager`、`EventManager`、`Event`（`app/sdk/events.py:6`、`:62`）；插件处理器实例由插件管理器注册的 resolver 解析（`app/runtime/extensions/plugin/manager.py:280-282`）。
- 一句话区分：广播事件（EventType）是异步的，入队后由消费线程/线程池处理，发布方通常不等待（strict 入口除外）；链式事件（ChainEventType）是同步的，按优先级串行调用处理器，返回值可被调用方消费；两者共用 `EventManager` 与运行时 `Event` 对象。

### 3.4 `EVENT_TYPE_NAMES` 翻译字典

- 定义：`EVENT_TYPE_NAMES = { EventType.PluginReload: "插件重载", ... }`（`app/schemas/types.py:338-374`），是普通 `dict`，键为 `EventType` 枚举成员，值为中文名。
- 条目数：**35**，与 EventType 成员一一对应（AST 核对无缺漏、无多余）；3.1 表“中文名”列即该字典的全部值。
- 用途：工作流 API 把事件类型展示为中文标题，取不到时回退 `event_type.name`（`app/api/endpoints/workflow.py:37` 导入、`:190` 使用）。
- 注意：中文名与成员上方源码注释可能略有差异，例如 `TransferComplete` 注释“媒体文件整理完成”（`app/schemas/types.py:279`）而字典为“整理完成”（`:346`）；`DownloadAdded` 注释“下载已添加”（`:291`）而字典为“添加下载”（`:352`）；`UserMessage` 注释“收到用户外来消息”（`:299`）而字典为“收到用户消息”（`:356`）。
- `ChainEventType` 没有对应的中文名翻译字典（源码未提供；全仓 `grep EVENT_TYPE_NAMES` 仅命中 `app/schemas/types.py:338` 与 `app/api/endpoints/workflow.py`）。

### 3.5 非事件枚举辨析（`SystemConfigKey` / `ProgressKey`）

- `SystemConfigKey`（`app/schemas/types.py:438-549`）：**53** 个成员（AST 统计），值为配置键名字符串（如 `Downloaders`、`MediaServers`、`AIAgentConfig` 等），用于系统配置读写（例如 `app/runtime/extensions/service.py:16`、`:53`、`:79-89` 的配置读取，`app/monitor/monitor.py:42` 的 `CONFIG_WATCH`）。**不是事件枚举**，未计入 3.1/3.2。
- `ProgressKey`（`app/schemas/types.py:553-563`）：**3** 个成员——`Search = "search"`、`FileTransfer = "filetransfer"`、`BatchRename = "batchrename"`（`:559-563`）。用于进度助手（`app/runtime/progress.py:37`、`app/chain/search/provider.py:611`、`app/chain/transfer/queue.py:133` 等），**不是事件枚举**。任务提示中提到的 Search/FileTransfer/BatchRename 属于此枚举，**不属于 ChainEventType**。
- 位置关系：`EventType` 定义在 `app/schemas/types.py:260-334`，`EVENT_TYPE_NAMES` 在 `:338-374`，`ChainEventType` 在 `:378-434`（止于 `SubscribeCompletionCheck`，`:434`）；`SystemConfigKey` 从 `:438` 开始，`ProgressKey` 从 `:553` 开始。它们只是相邻枚举，不是链式事件成员。

### 3.6 事件计数核对

- **EventType：35**（`app/schemas/types.py:260-334`；AST 统计成员赋值 35 个）。
- **EVENT_TYPE_NAMES：35**（`app/schemas/types.py:338-374`；与 EventType 成员一一对应）。
- **ChainEventType：26**（`app/schemas/types.py:378-434`；AST 统计 26 个，末位 `SubscribeCompletionCheck`）。
- 事件枚举成员合计：61（35 + 26）。
- `_PAYLOAD_MODELS`：61 条（35 EventType + 26 ChainEventType，AST 核对无遗漏）。
- `EVENT_CONTRACTS`：对 61 个枚举成员全量生成（`app/runtime/event/contracts.py:283-291`）。
- `_DURABLE_REQUIRED`：11；`_TARGET_PLUGIN`：2；`_HOST_ONLY`：3；`_SNAPSHOT_EVENTS`：12；`_INPUT_MODELS`：4；`_OUTPUT_MODELS`：4；`_SENSITIVE_FIELDS`：9 组（均见 `app/runtime/event/contracts.py:119-237`）。
- `SystemConfigKey`：53（非事件枚举）；`ProgressKey`：3（非事件枚举）。
- 数据表：**46**（见 2.17）；EventType：**35**；ChainEventType：**26**。

## 4. 黄金识别样本与复现

- **样本文件**：`crates/omni-meta/tests/fixtures/metainfo_golden_cases.json`，顶层 JSON 数组，共 **407** 条（`is_path=true` 71 条、标题输入 336 条），`id` 全部唯一。
- **结构**：每条含 `id`、`input`、`is_path`、`expected`、`source`；可选 `entry`（`find_metainfo` / `metavideo` / `is_anime` / `content_variant` / `words_matcher`）、`options`、`forbidden_fields`、`forbidden_title_substrings`。
- **来源**：`tests/fixtures/recognition/titles.py::meta_cases`（81 条）以及 `tests/domain/recognition/`、`tests/integration/recognition/` 等处的内联/参数化用例；字段词汇、子集比对语义、去重与排除项见 `upstream-metainfo-fixtures.md`。
- **校验**：`cargo test -p omni-meta` 会反序列化样本并断言条数为 407、字段形态合法、`id` 唯一。
- **复现方法**：以上游只读快照 `eba3840` 为准，静态扫描 `app/api/endpoints/*.py`、`app/api/routers.py`、`app/db/models/*.py`、`app/schemas/types.py` 与 `tests/` 相关用例；用 Python AST 统计方法装饰器并按 `RouterSpec` + `routes.extend` 还原完整路径；不运行上游服务、不修改上游仓库。
- **样本边界**：`expected` 以子集形式收录上游测试直接断言的字段（少数为与上游行为一致的补充期望，见 `upstream-metainfo-fixtures.md` §4.4），按「子集 + 约束」比对；`*_contains` / `*_startswith` / `*_nonempty` / `*_not_equals` / `parsed_title_stripped` 是约束断言，`forbidden_fields` / `forbidden_title_substrings` 是负向断言，Phase 2 回归器需按 `entry` 分派并完整实现。