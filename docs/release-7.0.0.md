# Haruki Sekai API 7.0.0：发版说明与升级指南

适用于从 6.35.0 升级。[English version](#english) 在文末。

7.0.0 是一次重构发版：仓库改成 Cargo workspace，节点间协议、版本身份、游戏客户端、配置、
鉴权、master 发布流水线和 schema 生成都换成了新的结构，同时修了一批生产上遇到过的问题。
对外的 HTTP 合同和现有配置文件都保持兼容；有意的行为变化全部列在
[第 3 节](#3-有意的行为变化清单)。按大版本发布，是因为 Rust 库 API 有不兼容的改动，
并且启动日志、`/health` 附加字段、`/metrics` 等运维面有新增。

## 1. 兼容性承诺

**保证兼容（HTTP 和配置）：**

- 公共 API：`/api/{server}/...`、`/image/{server}/...`、`/health`。
  - JSON 字段顺序、错误体 `{"result":"failed","status":...,"message":...}`、状态码映射不变。
  - `/health` 的 `status` 和 `degraded` 语义不变，Kuma 关键字监控不用改；
    只增加字段（见 3.1）。
  - `x-haruki-sekai-token` 的语义不变（grant 模型、开放模式、Redis 缓存 300 秒）。
    唯一的变化是带 `exp` 的 token 会校验 `exp`；目前签发的 token 都不带 `exp`，不受影响。
- 节点间协议 `/internal/*`：路径、envelope 格式、`kind` 字符串、`x-haruki-game-status`、
  按 content-type 的区分都不变（golden fixtures 逐字节锁定），旧版本的对端照常互通。
  有新增的请求头、响应头和响应字段，standby 会拒绝几类中继调用，未授权请求的状态码
  也有变化，全部列在第 3.2 节。
- Registry `/v1/*`：路径、contentHash 公式、ETag 与 Cache-Control 不变。
- master 产物字节、文件名不变；数据库表名、列名、唯一键不变。
  `ENGINE_VERSION` 仍为 `"1"`，升级不会触发 ingest 全量重写。
- 现有 YAML 原样能解析，且含义不变（包括 Go 时代遗留的键、重复的键）。
  新增的键都是可选的。
- standby 仍然在主控 IP 被封时接管：403/426 的回落逻辑保留。
- simple JWT 和 Hydra 各自独立开关；弃用的路径只警告，不删除。

**不保证：Rust 库 API。** 只有 HTTP 和配置是兼容合同。`haruki_sekai_api` crate 的公开
类型和函数在 7.0.0 里有删除、改名和签名变化，没有 `#[deprecated]` 过渡层；以后的小版本
也可能继续改。直接依赖这个库的用户请锁定版本，并按编译错误迁移。主要的变化：

- `SekaiClient` 的字段全部改为私有，改用访问器：`region()`、`config()`、`context()`、
  `version_state()` 等。`version_helper` 和 `apply_version` 已删除。
- `AccountSession::lock_api` 返回 `ApiGuard`。
- `MasterUpdater::new` 的签名变了，字段 `git_helper` 和 `asset_updater_servers` 已删除。
  `VersionSource::check` 改为返回 `Result<VersionCheck, AppError>`。
- `AppState`：`version_locks` 改为 `version_states`；新增 `producers` 和 `auth`；
  Redis 改为 `RedisSlot`。
- `Auth::default()` 和 `Auth::new(None, None)` 现在**拒绝**所有请求，开放模式只能通过
  `Auth::open()` 得到。
- `Ingester` 的 `registry` 字段改为 `source: IngestSource`。
- `SekaiClient::new` 和 `RegionContext::new` 改收 `Option<Arc<RegionSchema>>`。

## 2. 各部分改动

### 2.1 可观测性

- 新增 Prometheus `GET /metrics`。API、registry、ingest 都有，需要 bearer token：
  - API 用 `backend.internal_tokens.metrics` 或 `backend.internal_token`。
  - registry 和 ingest 在这两个都没配时，分别用 `registry.token`、`ingest.webhook_token`。
  - 没有任何 token 时返回 404，token 错误返回 401。
  - 所有指标及建议告警见 [metrics.md](metrics.md)。
- `/health` 增加以下字段，都不影响 `status`：
  - `routers`：各区 router 目标的熔断状态。
  - `dependencies`：Redis 或 master DB 仍在连接时出现。
  - `producers`：每个 master 生产者的最近结果。
  - `auth`：只在开放模式或启用 Hydra 时出现。
- 控制台日志现在会带上 span 字段：
  - 处理 HTTP 请求时带 `path=<路由模板>`，例如 `path=/api/{server}/{user_id}/profile`。
    不会是具体路径，所以日志里不出现玩家 UID 和查询串。
  - 游戏调用带 `[REGION]` 标签和 `endpoint=<类别>`。
  - 说明见 [metrics.md](metrics.md#log-context)。

### 2.2 安全与稳定性修复

- **registry 发布失败后会重试。** 6.35.0 里 sync 成功但 publish 失败的区服，之后永远不会
  再发布。现在会标记为待发布，退避 1 分钟起、翻倍到 30 分钟；启动时的 `publish_missing`
  也会补发。
- **生产者对持续失败的同一版本退避**：1、2、4、8、16 分钟，之后每 30 分钟一次。每分钟
  一次的版本检查不变。
- **版本检查登录与服务路径隔离。** 包括生产者每分钟的检查和 `/internal/login-probe`。
  检查失败不计入路由失败，不触发 standby 探测，不关闭 gate，也不计入 futility。
  但仍受 gate 半开节奏的限制，并保留 Provider 账号的延迟重试。
- **游戏维护单独记一种结果。** 维护期间的版本检查记为 `maintenance`，不再是 `failed`，
  也不计入 `consecutive_failures`。现有告警表达式不用改，维护时不会再误报。
- **所有 PostgreSQL 连接池的 statement cache 都限为 1。** 以前只有 ingest target 这样做，
  曾有 TW ingest 后端因此涨到 520 MB。
- **所有监听型程序收到 SIGTERM 都会优雅退出**，`docker stop` 不再等满 10 秒被 kill。
- **启动时 Redis 或 master DB 不可用不再退出进程。** `/health` 先显示 `degraded` 并附
  `dependencies`，连上后恢复。users DB 仍然 fail-closed。
- **公开图片路由合并并发请求。** 只有内容寻址的 custom music score 会在内存里缓存 60 秒。
- **CP 图片请求排队有上限。** 它会占账号的 api lock，但每个账号最多一张图片在排队，
  响应头必须在 10 秒内返回，避免未鉴权的图片请求拖住游戏调用。
- **CP 区 426 后少一轮登录风暴。** 版本检查遇到 426 后重登成功，会把新的 data/asset
  版本写进请求头。Provider 账号首次登录遇到 426 时也一样。
- **standby 不再因重复 reload 把已登录的 session 换掉。** reload 时没变的账号保留原
  session。
- **Hydra 加固：**
  - 永远不接受 ID token。
  - 未知 kid 的刷新限速只统计由未知 kid 触发的那些刷新。
  - 被拒绝的 `typ` 最多引用 32 个字符。
- `AppState` 默认的 `Auth` 改为全部拒绝，不再默认开放。

### 2.3 Workspace

- 根包 `haruki-sekai-api` 保持原来的 lib 名和全部二进制名，新增几个内部 crate，
  版本号保持 `0.0.0`，`publish = false`，跟随根包一起发布：
  - `crates/sekai-core`
  - `crates/sekai-crypto`
  - `crates/sekai-http`
  - `crates/sekai-internal`
  - `crates/sekai-schema`
- 发布归档现在包含 `egress_relay` 和 `Data/structures`，与镜像内容一致。
- 默认日志过滤（不设 `RUST_LOG` 时）同时覆盖 `sekai_core`、`sekai_crypto`、`sekai_http`、
  `sekai_internal`，搬进 crate 的代码照旧输出日志。

### 2.4 `/internal` 协议与能力 token

协议的权威说明见 [internal-protocol.md](internal-protocol.md)。

- 节点间调用统一由 `sekai-internal` 的 `InternalClient` 发出。请求带
  `x-haruki-internal-proto: 1`，token 为空时不发 `Authorization`。
- 鉴权在解析请求体之前完成，token 用常量时间比较。
- 新增可选的 `backend.internal_tokens.*`，每个只授予一种能力：
  `game_relay`、`account_push`、`app_identity`、`master_read`、`master_notify`、
  `egress_admin`、`metrics`。旧的 `internal_token` 仍等于拥有全部能力。
- **客户端不会自动从能力 token 回退到旧 token。** 每个 peer 条目只发它配置的那一个 token。
- 新增可选的 `backend.internal_listen`：把 `/internal` 和 `/metrics` 放到单独的地址上，
  公开端口对这两类路径返回 404。启动时会在任何账号登录之前完成校验和 bind。
- standby 守卫：区服配置了 `account_sync.receive` 且使用本地账号时，这个节点拒绝替对端
  调用以下接口，返回 `no_client`，调用方会转去下一个目标：
  - `/internal/sekai-api`
  - `/internal/sekai-image`
  - `/internal/login-probe`
  - `/internal/game-stream`

### 2.5 版本身份（VersionState）

- 每个区服只有一个 `VersionState`，负责版本文件、已应用的版本和四个身份请求头。
- 所有版本写入都通过 `apply(VersionEvent)` 完成。
- 版本文件的格式和文件名不变。standby 上外部 `sync-version.py` 写文件的方式也不用改。

### 2.6 客户端拆分、登录预算与 `x-haruki-gate`

- 内部重构：
  - 发往游戏主机的请求统一由 `GameTransport` 发出。
  - decoded 和 raw 两条路径共用一个重试循环（`RecoveryDriver`）和一张状态码表。
  - 账号来源抽象为 `CredentialSource`，CP/Nuverse 的差异放进 `Protocol` trait。
  - golden 请求记录锁定了发给游戏服的字节，重构前后一致。
- **登录预算** `servers.<region>.login_rate {burst, per_minute}`，代码里**默认开启**：
  - `burst` 默认为账号数的 2 倍，至少 10；每分钟补充 6 个。
  - 只有 relogin 和会话首次使用前的登录会消耗预算。
  - 启动和账号 reload 时的登录、egress 探测、版本检查都不受限。
  - `per_minute: 0` 表示关闭（[failover.md](failover.md#login-budget)）。
- **`x-haruki-gate: identity|route`**：附在中继调用的 `session_error` 和
  `upgrade_required` 错误 envelope 上。
  - 只有当另一条出口路由也返回 **426** 时才判为 `identity`。router 收到 `identity` 时
    不再回落到 standby，因为 standby 也会被拒，而且它登录会把主控的 session 挤掉。
  - 403 一律判为 `route`，所以 standby 仍然覆盖 IP 封禁。
- **relogin 时遇到维护，报告为维护（503 `under_maintenance`），不再回落到 standby。**

### 2.7 配置校验与 `auth` 段

说明见 [configuration.md](configuration.md) 和 [auth.md](auth.md)。

- 启动时每个程序都会打印以下几类日志：
  - 配置问题：`Config problem: ...`
  - 未知键：`Config key ... is ignored`
  - API 会再打印每个区服的角色（`serve` / `master`，可以显式声明，不写则推断）。
- `strict_config: true` 时，有配置问题就拒绝启动。默认关闭。
- 所有秘密字段都支持 `X_env` / `X_file`。只有真正读取该字段的程序会因为解析失败而停止。
- 新增 `auth` 段：
  - `auth.simple_jwt.enabled` 和 `auth.hydra.*` 各自独立开关。
  - 按请求头分派：`x-haruki-sekai-token` 走 simple JWT，`Authorization: Bearer` 走 Hydra。
  - 两种都关闭就是开放模式，启动时打印醒目的警告，`/health` 显示 `"auth":{"mode":"open"}`。
  - 已启用但配置不完整，会在任何登录之前退出。
  - 没有 `auth` 段时，按旧规则推断。
- simple JWT 的 `exp` **只在 token 带了它时才校验**，有 60 秒宽限。

### 2.8 master 发布流水线

- 生产者和 syncer 共用一条 `MasterPublisher`，阶段顺序固定：
  exports → prune → ingest → version → git → notify。
- 两次 dump 才删表的规则改为按 dump 版本判定：同一版本重复 dump 不算第二次。
- asset updater 改为后台调用：下载和发布不再等它。同一 payload 不会重复调用，
  新 payload 会取消旧的调用。
- `/health.producers` 和新指标可以看到每个生产者的状态。

### 2.9 弃用（8.0.0 删除）

以下功能仍按原样工作，启动时各打印一次 `Deprecated:` 警告。迁移方法见
[deprecations.md](deprecations.md)：

- in-sync 入库（`master_database.enabled`）和 `run_ingest`：改用 `master_ingest`，
  新增的 `ingest.source: local` 支持单节点、不需要 registry。
- registry 的 JSON 文件状态（`state_dsn` 为空）和 `fs` 内容存储：改用状态数据库加
  `blob_store: pg`。
- API 节点的 git 推送（生产者或 syncer 区服开启 `git.enabled`）：改由 `master_registry`
  推送。

另外删除了未使用的依赖 `opendal`、`figment` 和 tower-http 的 `cors` feature。

### 2.10 schema 单一源

- `tools/schemagen` 取代 `tools/ent_generator`。它由 `src/models` 和
  `tools/schemagen/overrides.yaml` 生成以下三样，CI 的 Schema drift 任务会检查已提交的
  文件是否最新：
  - `schema_info.json`
  - Haruki-Cloud 的 Ent schema
  - `docs/migrations/master_tables.sql`

  见 [schema.md](schema.md)。
- `ENGINE_VERSION` 改为由修订日志推导，值仍为 `"1"`。
- Nuverse schema bundle 可以按数据版本选择（目录模式），并检测是否过期。
  固定文件的配置行为不变，6.4.0 的 bundle 会被自动识别。
- 生成器的 master 键碰撞必须在 `master_key_decisions.json` 里显式决定。

## 3. 有意的行为变化清单

下面汇总了 6.35.0 → 7.0.0 所有提交说明里的有意变化，以及实施报告中的同类条目。

### 3.1 对外 HTTP（公共 API、`/health`、`/metrics`）

- `/health`：`version` 变为 `7.0.0`。另外增加 `routers`；`dependencies`（同时
  `degraded`，直到依赖连上）；`producers`（`lastResult` 可能是 `maintenance` 或
  `backoff`）；开放模式或启用 Hydra 时增加 `auth`。只开 simple JWT 的节点没有 `auth`
  字段。`status` 的判定规则不变。
- 新路径 `GET /metrics`：没有 token 时返回 404，token 错误返回 401。
- simple JWT：带数值型 `exp` 且已过期超过 60 秒，返回 401
  `Invalid token: ExpiredSignature`。不带 `exp` 的 token 不受影响。
- Hydra（新功能，生产未启用）：
  - 拒绝 ID token 和没有 `client_id` 的 token。
  - `typ` 必须是 `JWT` 或 `at+jwt`。
  - 有可选的 `allowed_client_ids`，不在名单里的返回 403。
  - JWKS 不可用时返回 503。
- 同时开启 simple JWT 和 Hydra 时，被拒的 token 不会再拿去试另一种方案。
- 公开图片：
  - 并发请求合并为一次。
  - custom music score 60 秒内的重复请求直接从内存返回，字节完全相同。
  - CP 图片会占账号的 api lock，每个账号最多一张图片排队，响应头必须在 10 秒内返回
    （6.35.0 是整次请求 45 秒）。仍然只尝试一次，和 6.35.0 一样。
  - 用账号获取的 CP 图片和 blob 现在向出口池报告结果：没有得到响应（包括 10 秒内没有
    响应头）会计入当前出口路由的连续失败。所以在配置了多条出口路由的 CP 区服上，图片
    失败也可能触发路由评估和切换；只有一条路由的区服不受影响。见
    [failover.md](failover.md)。
- relogin 时遇到维护，返回 503 `under_maintenance`，以前是 403 或 426 类错误。
  router 不再因此回落到 standby。

### 3.2 节点间（`/internal`）

- 未授权请求在读取请求体之前就被拒绝：返回 401，能力未启用时返回 404，以前可能是
  400/415/422。请求方法错误也先得到 401/404，而不是 405。
- 请求带 `x-haruki-internal-proto: 1`。token 为空时不再发送空的 `Bearer `。
- syncer 能识别 `/version` 和 `/bundle` 返回的错误 envelope，不会把它当作 tar 解包。
- standby 区服拒绝 sekai-api、sekai-image、login-probe、game-stream，返回 `no_client`。
  `PUT /internal/egress` 仍然可用。
- `sekai-api` 和 `sekai-image` 的 `session_error`、`upgrade_required` envelope，在 gate
  关闭时带 `x-haruki-gate` 响应头。收到 `identity` 的 router 不再回落。
- `GET /internal/egress` 在 gate 关闭时多出 `gateReason`。
- raw 路径（CP master 分片、`game-stream`）：
  - 代理返回的 502/504/429 等状态记为 `invalid_http_status`，会触发故障切换。
  - 426 时等 10 秒再登录一次。
  - 500 的错误信息带上响应体。

### 3.3 游戏客户端与登录

- 登录预算默认开启：预算耗尽时 relogin 立即失败，计入 `login_throttled_total`。
  `per_minute: 0` 恢复旧行为。
- 版本检查失败不再切换出口、探测 standby、关闭 gate。遇到维护时记为 `maintenance`。
- 版本检查遇到 426 后重登成功，会采纳新的 data/asset 版本。Provider 首次登录遇到 426
  也会采纳，用一次 metadata 请求代替一次额外的登录。
- 账号 reload 保留没变化的 session，按顺序串行执行。只有账号集合变化时才 reset
  gate 和 futility。
- 生产者给 asset updater 的 `app_version`，以及 login-probe 报告的值，改为"已应用的
  身份"。只有在外部进程直接写版本文件时，这两个值才会与文件内容不同。
- remote-account 生产者不再校验它用不到的 provider 和 egress 配置。以前因此被跳过的
  生产者，现在会运行。

### 3.4 master、registry、ingest

- registry 重试失败的发布，按 1 → 30 分钟退避；启动时补发版本领先于 `current` 的区服。
  手动 `POST /publish` 会清掉待重试标记。
- 生产者对失败的同一版本退避，指标里新增 `backoff` 结果。
- 两次 dump 规则按版本判定。pending 文件增加可选的 `dump` 键，旧版本会忽略它。
- asset updater 改为后台调用，下载和发布不再等它，同一 payload 不重复调用。
- `Master data updated` 改在整条流水线跑完后才记录。
- 同时服务该区服的 syncer，同步后会立即更新 data/asset 请求头。生产上没有这种节点。
- `ingest.registry_url` 有了默认值，缺失时由解析错误变为 validate 报告的问题。
  `ingest.source: local` 为新功能。

### 3.5 启动、配置与日志

- 新增的启动日志行：
  - `Config problem: ...`
  - `Config key ... is ignored`
  - `Roles: ...`
  - `Deprecated: ...`
  - `Login budget off`
  - 能力摘要
  - schema bundle 版本
  - 开放模式警告
- 配置会读取 `X_env` / `X_file`。以前它们被当作未知键忽略，现在会解析；解析失败时，
  读取该字段的程序拒绝启动。内联的 `X` 不为空时仍以内联值为准，所以同时写了两者的旧配置
  含义不变（多余的键记为 ignored）。
- 以下键可以不写，改用 `_env` / `_file` 或 `token_file`，但值为空时仍会拒绝启动：
  - `egress_relay.token`
  - `ingest.targets[].dsn`
  - `account_provider.token_env`
- `login_rate.per_minute` 为负数或非有限值时，加载配置就报错。
- `serve` 和 `master` 现在是设置项，值无效时会解析失败。
- external provider 的错误信息由 `missing field token_env` 改为
  `needs token_env or token_file`。
- 公开的 host/port 无法解析时，以退出码 1 退出，不再 panic。两个监听地址都在登录之前
  bind。
- 日志：
  - span 字段出现在控制台。
  - HTTP 请求带 `path=<路由模板>`，游戏调用带 `endpoint=<类别>`。
  - 原来 DEBUG 级别的 TraceLayer span 换成了 INFO 级别的 `request` span。
  - server loop 的日志 target 改为 `sekai_http::server`。
  - 生产者遇到维护时，开始和结束各打一行，不再每分钟一行错误。
- Nuverse 中未映射的键，每个进程只警告一次。

### 3.6 发布产物与 CI

- 发布归档增加 `egress_relay` 和 `Data/structures/`。
- asset updater 和 music_metas 请求的 User-Agent 版本号变为 `7.0.0`。
- 预发布 tag `v<版本>-<commit>` 用于测试版（见第 6 节）。正式 tag 的行为不变。

## 4. 升级指南

1. **配置向后兼容**：6.35.0 的配置文件不用改就能启动，含义也相同。
   - 升级后先读启动日志，处理 `Config problem:` 和 `Config key ... is ignored`
     （Go 时代的键会出现在这里，可以删掉）。
   - 所有节点的 `Deprecated:` 应为零。
2. **首次部署关闭登录预算。** 每个跑 `haruki-sekai-api` 的节点，每个区服都写：

   ```yaml
   servers:
     jp:
       login_rate: {per_minute: 0}   # 首次部署专用；观察一周后删掉这一行即开启
   ```

   观察一周 `haruki_sekai_login_attempts_total` 和 `haruki_sekai_relogins_total`，
   再删掉这一行（或者写入想要的速率）来开启。`per_minute: 0` 不论 `burst` 写多少都不会
   拒绝登录。旧版本二进制会忽略这个键，回滚不受影响。
3. **simple JWT 的 `exp` 规则**：只有带 `exp` 的 token 才校验。目前签发的 token 都不带
   `exp`，所以没有影响。以后签发方如果加上 `exp`，就会按 60 秒宽限执行。
4. **能力 token 的切换顺序**（可选，在 7.0.0 稳定运行后进行；见
   [internal-protocol.md](internal-protocol.md#rollout-order)）：
   1. 升级所有节点。
   2. 在接收方加上 `backend.internal_tokens`，保留 `internal_token`。
   3. 按接收方类型切换调用方的 token：指向 `master_registry` 的 notify 条目仍用
      `registry.token`，指向 `master_ingest` 的仍用 `webhook_token`。
   4. 所有调用方都切完之后，再删除旧的 `internal_token`。

   客户端不会自动回退，切错会得到 401。
5. **`internal_listen` 作为单独的一次变更**，不要和升级同时做。按
   [internal-protocol.md](internal-protocol.md#rollout-without-a-gap) 的顺序执行：
   先给 router 加第二个 upstream，再设置 `internal_listen`，然后切换单 URL 的调用方。
6. **秘密改用 `_env` / `_file`**（可选）：在 7.0.0 稳定后再改。改完之后，回滚到旧版本
   之前要先把明文值写回配置。
7. **`strict_config`**（可选）：先在没有它的情况下部署，把每个 `Config problem` 处理掉，
   再在该节点上打开（[configuration.md](configuration.md#rolling-out-strict_config)）。
8. **自定义 `RUST_LOG`**：如果只写了 `haruki_sekai_api=...`，需要补上 `sekai_http`、
   `sekai_core`、`sekai_crypto`、`sekai_internal`，否则 server loop 等日志会消失。
   镜像默认的 `RUST_LOG=info` 不受影响。
9. **按日志 grep 的告警**：游戏调用的 `path=<游戏路径>` 改成了 `endpoint=<类别>`，
   请求日志改为 `path=<路由模板>`，需要按模板匹配。
10. **Hydra**：单独上线，见 [auth.md](auth.md#rolling-out-hydra)。需要配置持久化的
    `jwks_cache_path`，上线后 `/health` 应显示 `auth.hydra.source: remote`。
11. **Prometheus**：经私网抓取各节点的 `/metrics`，使用已有的 internal token 或
    `internal_tokens.metrics`。告警建议见 [metrics.md](metrics.md#suggested-alerts)。
    `master_consecutive_failures >= 3` 现在不会在维护时误报。

## 5. 弃用

[deprecations.md](deprecations.md) 中列出的功能在 7.0.0 弃用，**8.0.0 删除**：

- in-sync 入库和 `run_ingest`
- registry 文件状态和 `fs` 内容存储
- API 节点的 git 推送

本项目自己的生产节点都没有用到这些功能。外部用户请在升级到 8.0.0 之前完成迁移。
使用 MySQL 或 SQLite 做 in-sync 入库的用户目前没有直接替代方案，请在 8.0.0 之前提 issue。

## 6. 发布流程：测试版 7.0.0-<sha> → 正式版 7.0.0

`Cargo.toml` 中的版本号是 `7.0.0`。测试版用预发布 tag `v7.0.0-<sha7>` 标识，其中
`<sha7>` 是被打 tag 的 main 提交的前 7 位（或更多位）。之后在**同一个提交**上打正式 tag
`v7.0.0`，两次都会 promote 同一个 `:sha-<sha>` 镜像，所以正式版的字节就是已验证过的
测试版。

1. 整套改动合入 `main`，等这个提交的 `CI OK` 变绿。CI 会推送
   `ghcr.io/team-haruki/haruki-sekai-api:sha-<sha7>`。
2. 打测试版 tag：

   ```bash
   sha=$(git rev-parse --short=7 origin/main)
   git tag v7.0.0-$sha origin/main && git push origin v7.0.0-$sha
   ```

   如果 7 位全是数字并且以 0 开头（这不是合法的 semver），就多取几位，直到含有字母。
3. `Release` workflow 执行以下步骤：
   1. gate 从 tag 取版本，并等待 `CI OK`。
   2. `Pre-release tag` 任务检查 tag 是否为 `v<Cargo 版本>-<该提交 sha 前缀>`。
   3. 构建归档。
   4. 把 `:sha-<sha>` 重新打标为 `:7.0.0-<sha7>`。只有这一个标签，**不会**更新
      `:7.0`，也**不会**更新 `:latest`。
   5. 发布 GitHub **pre-release**，不会被标记为 latest。
4. 按第 7 节部署 `:7.0.0-<sha7>` 并验证。它和 `:sha-<sha7>` 是同一个 digest。
   程序自己报告的版本是 `7.0.0`（`/health` 的 `version`、`haruki_sekai_build_info`），
   测试版要靠镜像 tag 或 digest 区分（镜像 label `org.opencontainers.image.version` 为
   `main-<sha7>`）。
5. 验证通过后，在**同一个提交**上打 `v7.0.0`，`:7.0.0`、`:7.0`、`:latest` 都会指向
   同一个 digest，然后发布正式 GitHub Release。
   - 各节点把 compose 里的 tag 改成 `:7.0.0` 即可。digest 相同，可以留到下次计划内重启
     时生效；如果立刻重启，同样要避开第 7 节列出的时段。
6. 如果测试中需要修复：修复合入 main，用新提交的 sha 打新的 `v7.0.0-<sha7>`，从第 7 节
   第 1 步重新部署。正式的 `v7.0.0` 只打在最后验证通过的那个提交上。
7. GitHub Release 的正文按 `RELEASE_NOTES.md` 标准，从本文的英文部分整理。不要写节点名、
   内网地址或服务器路径。

## 7. 上线顺序、验证与回滚

### 7.1 时段与通用规则

- 避开 SekaiColo 的禁止时段 **03:01–04:15 CST**。
- 避开烤森窗口：
  - 日服 04:00 / 16:00 CST（本地 05:00 / 17:00）
  - 国服、TW 05:00 / 17:00 CST
  - KR 04:00 / 16:00 CST（本地 05:00 / 17:00）
  - EN 08:00 / 20:00 CST，全年不变。EN master `configs` 里的 `mysekai_refresh_hour`
    是 12，按 UTC 计即 12:00 / 00:00 UTC（太平洋时间冬令时 04:00 / 16:00、夏令时
    05:00 / 17:00），CST 时刻不跟随夏令时变化。
    JP 的这个值是 5，即本地 05:00。如果 EN 的值变了，按新值重新换算。

  主控重启会有约 10 秒的游戏 API 中断。
- 一次只动一个节点，前一个节点验证通过后再动下一个。
- 部署前记下每个节点当前的镜像 tag，回滚时用。
- 首次部署时每个区服都写 `login_rate: {per_minute: 0}`（见第 4 节）。不要同时开启
  `internal_listen`、能力 token、`_env`/`_file` 或 `strict_config`。
- **采集真实 master fixture**：建议在部署测试版之前，趁主控还在 6.35.0 时，按
  [master-fixtures.md](master-fixtures.md) 在主控节点上为 JP 和 EN 各采集一个 case
  （只能在主控上采，不能在 standby 上采），然后在构建机上用 7.0.0 的代码跑一次 harness。

### 7.2 顺序

所有节点都先部署测试版 `7.0.0-<sha7>`。下面按角色写，节点名与角色的对应记在私有的
运维记录里：

1. **standby**：先上 standby。如果 standby 同时是其他服务的备用入口，一并验证这些入口。
2. **主控**：先上 API，再上同一节点的 registry。
3. **master_ingest 节点**。
4. **出口中继（`egress_relay`）节点**：逐个重启。重启前先用 `GET /internal/egress`
   确认 CN 当前的活动路由不经过这个中继。

在测试版上，每个区服都至少经历一次 master 数据更新，并且没有触发任何回滚条件之后，
才发布正式的 `v7.0.0`。

### 7.3 各节点验证判据

所有节点：

- 启动日志：
  - `Deprecated:` 为零。
  - `Config problem:` 和 `is ignored` 的条目都是已知的。
  - 打印了能力摘要，且不包含 token 内容。
- 只看 `haruki-sekai-api` 节点（主控和 standby；registry、ingest、出口中继不会打印）：
  每个启用的区服都打印了一行
  `<REGION> Login budget off (login_rate.per_minute: 0): relogins are not rationed`。
- `/health` 返回 200，`status` 与升级前一致，Kuma 不用改。
- `/metrics` 用已有的 internal token 经私网抓取返回 200。
- `docker stop` 很快退出，不再等满 10 秒。

standby：

- 启动日志里各区的角色行以 `Roles: serve standby` 开头，完整格式是
  `<REGION> Roles: serve standby (inferred), master <角色> (inferred)`（显式声明时括号里是
  `declared`）。可以用 `grep 'Roles: serve standby'` 检查。
- schema bundle 被识别为 6.4.0：`haruki_sekai_nuverse_schema_bundle_info{game_version="6.4.0"}`，
  且 `haruki_sekai_nuverse_schema_stale` 为 0。
- `haruki_sekai_internal_standby_refusals_total` 恒为 0。
- 主控上没有 `points at a node this node pushes the region's accounts to` 这条配置问题。
- 上线前确认没有任何调用方对 standby 调用 `/internal/sekai-api`、`sekai-image`、
  `login-probe`、`game-stream`。
- `sync-version.py` 定时任务照常工作：app-identity 推送返回 200。
- 主控维护期间，standby 不再替主控登录。

主控 API：

- `/health.producers` 五个区都正常；`haruki_sekai_master_last_result` 正常。
- 维护期间结果为 `maintenance`，`haruki_sekai_master_consecutive_failures` 不上涨。
- `haruki_sekai_version_probe_logins_total{result="failed"}` 保持在低位。
- `haruki_sekai_game_http_requests_total` 中 4xx 的比例与升级前相当。
- `haruki_sekai_login_throttled_total` 为 0，因为预算已关闭。
- `haruki_sekai_router_requests_total{outcome="identity_gate"}` 只可能出现在 CN。
- 数据更新后，CP 区（JP/EN）不再出现 426 风暴。
- 第一次资源更新时，观察 `haruki_sekai_asset_updater_calls_total` 中各 outcome 的数量，
  尤其是 409（busy）。
- 每个区服的第一次数据更新后，master git 仓库的提交 diff 只包含数据变化，没有整表的
  格式变化。

主控 registry：

- 启动时 `publish_missing` 预计不会触发发布。检查日志里有没有 `publishing again`。
- 重启前后，`/v1/master/{region}/current` 的 ETag 不变。
- 版本滞后监控保持安静。

master_ingest：

- 保持默认的 `source: registry`。`/health` 除 `version` 外字节不变。
- `ENGINE_VERSION` 仍为 `"1"`，不应出现整表重写：
  `haruki_sekai_ingest_rows_written_total` 与平时的增量相当。

出口中继：

- CN 的出口路由状态正常（`GET /internal/egress`），没有异常的切换
  （`haruki_sekai_egress_switches_total`）。

### 7.4 回滚

- **回滚方式：** 把该节点 compose 里的镜像换回上一个 tag，然后重启。
- **新增的配置键旧版本都会忽略**（没有 `deny_unknown_fields`），`login_rate` 也是。
  有三个例外，所以这三类改动只在稳定运行之后再做：
  - 已经改用 `X_env` / `X_file` 的秘密，旧版本读不到。
  - 启用 `internal_listen` 后，调用方已经改了 URL。
  - 已删除旧的 `internal_token`。
- **其他数据都兼容旧版本：**
  - pending 文件里新增的 `dump` 键，旧版本会忽略。
  - 版本文件、账号文件、`synced-accounts.json`、registry 状态和 ingest 状态的格式都没变。
- **Hydra**：如果启用了 Hydra 再回滚，用 `Authorization: Bearer` 的调用方会得到 401
  `Missing token`。

## 8. 已知限制与未处理的问题

- 真实 master payload 的字节对比 harness 已在 CP 区服的真实数据上通过：JP 7.2.0.11
  （424 个文件）和 EN 6.1.51.20（417 个文件）与 6.35.0 写出的目录逐字节一致，contentHash
  与 registry 一致。Nuverse 区服（TW/KR/CN）还没有采集真实 case。
- **目录模式（`nuverse_schema_bundles_dir`）先不要开启。** 它在并发切换 bundle 时有已知问题
  （API 响应可能用错 bundle 还原、修复后的 bundle 不会被 master 解码重新选中等），见 #202。
  固定文件模式（所有现有部署）只有一个 bundle，不受影响。
- 其余 review 发现（包括 CodeRabbit 在 PR 上的意见）统一记在 #202。
- C# Nuverse schema 生成器（`tools/nuverse_schema_generator`）在这次改动后从未编译或运行过，
  构建机上没有 .NET SDK。首次 `dotnet run` 时需要用已提交的 bundle 核对输出。
- session token 只保存在内存里，主控重启必然全量登录。登录预算耗尽不会告知对端；
  没有剩余预算的 gauge。CP 图片不做 403/426 恢复。
- 未处理的 review 小问题，留作后续：
  - **metrics：**
    - 换出口后的 relogin 被标成 `first_use`。
    - 重启后 `master_data_version_info` 和 registry 的最后发布时间为空，直到下一次发布；
      `master_data_version_info` 还会留下旧的 series。
    - 登录指标不区分探测登录和服务登录。
    - lock 等待指标是按区服统计的，而且只覆盖 `call_api`。
    - router 标签可能重名。
    - Nuverse 只警告一次的逻辑，每行都要做一次 `format!`。
    - MasterSyncer 和 egress_relay 没有埋点。
    - 鉴权没有指标。
  - **workspace 边界测试：**
    - 只匹配字面字符串。
    - registry 仍经由 `updater::sync` 间接依赖 client。
    - 有两个测试手写了五区列表。
  - **VersionState：**
    - `FileReread` 可以在内存里让版本倒退。
    - `AppState::version_state` 的回退分支每次调用都新建实例。
    - `with_version_state` 不校验区服和路径。
  - **客户端：**
    - decoded 路径读 body 出错时的归类可能与 raw 路径不同。
    - raw 路径读 500 的 body 最多等 120 秒。
    - `retry_upgrade_login` 遇到维护的分支没有测试。
    - Provider 登录自带一张状态码表，文档没写。
    - `lock_login` / `lock_api` 仍是 pub。
    - gate 关闭后，probe 的 426 分支会多重读一次文件，日志也有误导。
    - 协议 golden 没覆盖 master 下载请求。
    - MySekai 格式校验用了通配分支。
    - 远端生产者忽略 provider/egress 配置这一点没有测试。
  - **master 流水线：**
    - Nuverse 的 dump 键是 data/cdn 的组合，dataVersion 单独变化时同一个 CDN 包仍会被算作
      第二次 dump。
    - asset updater 的 outcome 标签没有测试。
    - 生产者每次 dump 都重写所有文件（mtime 会变）。
    - 版本没变时不做 git 对账。
  - **schemagen：**
    - DDL 补上缺失的唯一索引会改变 ingest key 并导致整表重写，而且索引不是 CONCURRENTLY
      建的。
    - DDL 不删除被取代的旧唯一索引。
    - 添加模型的步骤漏了 `master_file_stems.json`。
    - Schema drift 任务没有固定 toolchain。
    - `lock_timeout` 的注释夸大了保护效果。
    - engine_version 测试把 `"1"` 写死。
    - CREATE TABLE 的列名没加引号，保留字列表也不全。
  - **auth：**
    - 不支持不透明 token。
    - leeway 固定 60 秒。
  - **ingest：**
    - MySQL/SQLite 的 in-sync 入库用户没有替代方案。
    - 没有 one-shot 模式。
- `release.yml` 的 `Pre-release tag` 任务是本仓库的定制任务，因为共享的 `release-gate.yml`
  只能要求 tag 等于 `v<版本>`。按 AGENTS.md，模板缺的功能应在上游补：需要在
  `seiunx-dev/ci-templates` 提 issue（尚未提），给 `release-gate.yml` 的版本检查加上
  `v<版本>-<commit>` 预发布后缀的选项。上游支持并发布到 `@v1` 之后，删掉这个任务和
  gate 的 `version-source` 条件。

---

## English

Haruki Sekai API 7.0.0 is a restructuring release, upgrading from 6.35.0.

### Compatibility

The HTTP and configuration contracts are kept:

- Public `/api`, `/image` and `/health`: ordered JSON, error bodies, status mapping, the
  `status` / `degraded` semantics, and `x-haruki-sekai-token` semantics.
- `/internal/*` envelopes and kinds, registry `/v1/*`, master output bytes, database table
  and column names. `ENGINE_VERSION` stays `"1"`, so nothing is re-ingested.
- Every existing YAML file parses with the same meaning. Every new key is optional.
- The standby still covers primary IP bans.

**The Rust library API is not a stability promise.** Public types and functions of the
`haruki_sekai_api` crate changed without deprecation shims:

- `SekaiClient`'s fields are private.
- `MasterUpdater::new`, `VersionSource::check` and the `AppState` fields changed.
- `Auth::default()` now denies every request.
- `Ingester.registry` became `source`.

### What changed

- **Observability.**
  - Token-gated `GET /metrics` on the API, registry and ingest ([metrics.md](metrics.md)).
  - `/health` gains `routers`, `dependencies`, `producers` and, in open mode or with Hydra,
    `auth`.
  - Log lines show span fields: the HTTP route template (`path=/api/{server}/{user_id}/profile`,
    never a player id) and the game call kind (`endpoint=`).
- **Fixes.**
  - A failed registry publish is retried with backoff and repaired at startup.
  - A master version whose production keeps failing is backed off.
  - Version-check logins no longer move egress routes or close the login gate.
  - Game maintenance is its own producer result and does not count as a failure.
  - Every PostgreSQL pool keeps at most one prepared statement per connection.
  - All binaries stop gracefully on SIGTERM.
  - The API starts while Redis or the master database is down (`degraded` until they
    answer).
  - Public images are coalesced.
  - Fewer relogin storms after a data update on JP/EN.
  - Hydra refuses ID tokens.
- **Workspace.** Internal crates `sekai-core`, `sekai-crypto`, `sekai-http`,
  `sekai-internal` and `sekai-schema` (version 0.0.0, unpublished). Release archives now
  include `egress_relay` and `Data/structures`.
- **`/internal` protocol** ([internal-protocol.md](internal-protocol.md)).
  - Per-capability `backend.internal_tokens`; the legacy `internal_token` still grants all
    capabilities, and callers never fall back from one token to the other.
  - An optional separate `backend.internal_listen`.
  - Standby regions refuse game calls relayed by peers.
  - Auth runs before the body is read.
- **Version identity.** One `VersionState` per region owns the version file and the
  identity headers.
- **Game client.**
  - Split into a transport, a recovery driver, credential sources and a protocol trait.
  - A per-region login budget, `servers.<region>.login_rate`, on by default.
  - An `x-haruki-gate: identity|route` verdict on relayed login errors: only a 426 through
    another route counts as `identity`; a 403 stays `route`.
  - Maintenance during a relogin is reported as maintenance and does not fall back to the
    standby.
- **Config and auth** ([configuration.md](configuration.md), [auth.md](auth.md)).
  - Startup checks: problems, unknown keys and region roles; optional `strict_config`.
  - `X_env` / `X_file` for every secret.
  - An `auth` section that switches simple JWT and Hydra independently.
  - Simple JWT `exp` is checked only when present (60 s leeway).
- **Publish pipeline.**
  - One pipeline for the producer and the syncer.
  - The two-dump prune rule is keyed by version.
  - Asset-updater calls run in the background.
- **Deprecations** ([deprecations.md](deprecations.md)): the in-sync ingest and
  `run_ingest`, the registry file state and `fs` blob store, and git push from an API node
  are deprecated and will be **removed in 8.0.0**. Each logs a startup warning;
  `master_ingest` gains `ingest.source: local` for single-node setups.
- **Schema source** ([schema.md](schema.md)).
  - `tools/schemagen` generates `schema_info.json`, the Ent schemas and the master DDL.
    CI fails on drift.
  - Nuverse schema bundles can be chosen by data version and are checked for staleness.

### Intentional behaviour changes

This is the same list as section 3 of the Chinese text.

**Public HTTP (`/api`, `/image`, `/health`, `/metrics`):**

- `/health`: `version` is `7.0.0`. New fields: `routers`; `dependencies` (with
  `degraded` until Redis or the master database answers); `producers` (`lastResult` can be
  `maintenance` or `backoff`); `auth` in open mode or with Hydra (a node with only simple
  JWT has no `auth` field). The rules for `status` are unchanged.
- New `GET /metrics`: 404 when no token is configured, 401 on a wrong token.
- Simple JWT: a token with a numeric `exp` more than 60 s in the past gets
  `401 Invalid token: ExpiredSignature`. Tokens without `exp` are unaffected.
- Hydra (new, off unless configured): ID tokens and tokens without `client_id` are refused;
  `typ` must be `JWT` or `at+jwt`; the optional `allowed_client_ids` answers 403 to other
  clients; 503 while the JWKS is unavailable.
- With simple JWT and Hydra both on, a refused token is not retried against the other
  scheme.
- Public images: concurrent requests are coalesced, and a custom music score is served
  from memory for 60 s (identical bytes).
- CP images take the account's API lock, at most one image per account waits for it, and
  the response headers are due within 10 s (6.35.0: 45 s for the whole request). They are
  still tried once, as in 6.35.0.
- CP images and blobs fetched with an account now report to the egress pool: a fetch that
  gets no answer (including no headers within 10 s) counts toward the active route's
  failure streak, so on a CP region with several egress routes an image failure can lead
  to a route switch. Single-route regions are unaffected.
- A relogin that hits maintenance answers 503 `under_maintenance` (previously a 403/426
  style error), and the router no longer falls back to the standby for it.

**Between nodes (`/internal`):**

- Unauthorized requests are refused before the body is read: 401, or 404 when the
  capability is not enabled (previously 400/415/422 were possible). A wrong method also
  gets 401/404 first instead of 405.
- Requests carry `x-haruki-internal-proto: 1`; an empty token no longer sends an empty
  `Bearer `.
- The syncer recognises an error envelope from `/version` and `/bundle` instead of
  unpacking it as a tar.
- A standby region refuses `sekai-api`, `sekai-image`, `login-probe` and `game-stream`
  with `no_client`; the caller moves to its next target. `PUT /internal/egress` still
  works.
- `session_error` and `upgrade_required` envelopes from `sekai-api` and `sekai-image` carry
  an `x-haruki-gate` response header while the gate is closed; a router that receives
  `identity` does not fall back.
- `GET /internal/egress` gains `gateReason` while the gate is closed.
- Raw paths (CP master splits, `game-stream`): a 502/504/429 from a proxy is
  `invalid_http_status` and triggers failover; a 426 waits 10 s and logs in once more; a
  500's error message includes the response body.

**Game client and logins:**

- The login budget is on by default: with the budget spent a relogin fails at once and
  counts in `login_throttled_total`. `per_minute: 0` restores the old behaviour.
- A failed version check no longer moves the egress route, probes the standby or closes
  the gate. Maintenance is recorded as `maintenance`.
- After a 426 on a version check, a successful relogin adopts the new data/asset
  versions; so does a Provider's first login after a 426 (one metadata request instead of
  one more login).
- An account reload keeps unchanged sessions and runs serially; only a changed account
  set resets the gate and futility.
- The `app_version` a producer sends to the asset updater, and the value login-probe
  reports, are the applied identity. They differ from the version file only when an
  external process writes that file directly.
- A remote-account producer no longer validates provider and egress settings it does not
  use; a producer skipped for that reason before now runs.

**Master, registry, ingest:**

- The registry retries a failed publish with backoff from 1 to 30 minutes and, at
  startup, publishes regions whose version is ahead of `current`. A manual
  `POST /publish` clears the retry mark.
- A producer backs off a version that keeps failing; metrics gain a `backoff` result.
- The two-dump prune rule is keyed by dump version. The pending file gains an optional
  `dump` key that older versions ignore.
- Asset-updater calls run in the background; downloads and publishing no longer wait for
  them, and the same payload is not sent twice.
- `Master data updated` is logged after the whole pipeline finishes.
- A syncer that also serves the region updates the data/asset request headers right after
  a sync.
- `ingest.registry_url` has a default, so a missing one is a validation problem instead of
  a parse error. `ingest.source: local` is new.

**Startup, configuration and logs:**

- New startup lines: `Config problem: ...`, `Config key ... is ignored`, `Roles: ...`,
  `Deprecated: ...`, `Login budget off`, a capability summary, the schema bundle version
  and the open-mode warning.
- `X_env` / `X_file` keys are now read. They used to be ignored as unknown keys; a value
  that cannot be resolved now stops the program that reads that setting. A non-empty
  inline `X` still wins, so a file that has both keeps its 6.x meaning (the leftover key is
  logged as ignored).
- `egress_relay.token`, `ingest.targets[].dsn` and `account_provider.token_env` may be
  omitted in favour of `_env` / `_file` or `token_file`; an empty value still stops the
  program.
- A negative or non-finite `login_rate.per_minute` fails config loading.
- `serve` and `master` are now settings; an invalid value fails parsing.
- The external provider's error text changed from `missing field token_env` to
  `needs token_env or token_file`.
- An unresolvable public host/port exits with code 1 instead of panicking. Both listen
  addresses are bound before any login.
- Logs show span fields: HTTP requests carry `path=<route template>`, game calls
  `endpoint=<kind>`. The DEBUG TraceLayer span became an INFO `request` span; the server
  loop logs under `sekai_http::server`; a producer logs the start and end of maintenance
  instead of an error every minute.
- An unmapped Nuverse key is warned about once per process.

**Release artifacts and CI:**

- Release archives include `egress_relay` and `Data/structures/`.
- The User-Agent of asset-updater and music_metas requests reports `7.0.0`.
- Pre-release tags `v<version>-<commit>` publish test builds. Formal tags behave as
  before.

### Upgrading

1. Deploy without config changes; read the startup log and fix `Config problem:` lines.
2. On the first deploy, set `login_rate: {per_minute: 0}` under every region and remove
   it after a week of observation.
3. Make each of the following a separate change after 7.0.0 runs stably, because rolling
   back past it needs care:
   - capability tokens: receivers first, then callers per receiver type, the legacy token
     removed last
   - `internal_listen`
   - `_env` / `_file` secrets
   - `strict_config`
4. A custom `RUST_LOG` that names only `haruki_sekai_api` must add `sekai_http`,
   `sekai_core`, `sekai_crypto` and `sekai_internal`.
5. Log-based alerts must match route templates and `endpoint=`.

**Rollback** is the previous image tag. Older binaries ignore every new key, except
secrets moved to `_env` / `_file`, a moved `internal_listen` and a removed legacy
`internal_token`.

**Rollout order.** Standby first, then the primary (API, then registry), then the ingest,
then egress relays one at a time. Avoid the region's daily reset windows. Stay on the test
build until every region has gone through a master data update.

### Test build, then release

The test build is the pre-release tag `v7.0.0-<sha7>` on the main commit that `CI OK`
passed. It publishes only the image tag `:7.0.0-<sha7>` (no `:7.0`, no `:latest`) and a
GitHub pre-release. Its binaries report version `7.0.0`; tell the test build apart by the
image tag or digest. Once it is verified, tag `v7.0.0` on the same commit: the same image
digest becomes `:7.0.0`, `:7.0` and `:latest`.

### Known limitations

- The master byte-equality harness passed on real CP payloads: JP 7.2.0.11 (424 files) and EN 6.1.51.20 (417 files) are byte-identical to what 6.35.0 wrote, with matching contentHash. No real Nuverse (TW/KR/CN) case has been captured yet.
- **Keep directory mode (`nuverse_schema_bundles_dir`) off.** It has known races when it switches bundles (an API response can be restored with the wrong bundle; a repaired bundle is not re-picked for master decodes); see #202. Fixed-file mode, used by every existing deployment, has a single bundle and is not affected.
- The C# Nuverse schema generator has not been compiled since its changes.
- Session tokens live in memory only.
- Several review minors remain open; they are listed in section 8 of the Chinese text and in #202.
