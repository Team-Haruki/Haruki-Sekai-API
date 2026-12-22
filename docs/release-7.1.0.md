# Haruki Sekai API 7.1.0：发版说明与升级指南

适用于从 7.0.0 升级。[English version](#english) 在文末。

7.1.0 收尾 7.0.0 评审留下的问题（#202）：Nuverse schema 补全、指标补齐、版本身份发布原子化、
master DDL 分步执行、目录模式可以开启、客户端与鉴权的若干修复，以及依赖更新。对外 HTTP
合同、节点间协议和现有配置文件都保持兼容；新增的配置项全部可选，缺省时行为与 7.0.0 相同。
有意的行为变化列在[第 2 节](#2-有意的行为变化)。

## 1. 改动一览

| 方面 | 改动 | PR |
|---|---|---|
| Nuverse schema | 新增 `Data/structures/6.4.0-r2`：补 `billingShopItemRandomBoxGroups`（原为裸数组）和 `cardCostume3ds.isInitialObtainHair`（原被丢弃）；其余文件与 6.4.0 逐字节一致。生成器新增 `--suite-master-keys`、`--field-additions` | #205 |
| Nuverse schema | 无 schema 的 master 表只在行是位置数组时告警/计数（按名字编码的表不丢数据） | #205 |
| Nuverse schema | 目录模式（`nuverse_schema_bundles_dir`）的并发切换问题全部修复，可以开启；启动检查报告被忽略或不可用的目录 | #209 |
| 中继 | 容器内监听 `0.0.0.0` / `::` 不再报配置问题（启动时提醒只在内网地址发布端口） | #206 |
| 指标 | 锁等待覆盖所有路径（`purpose` 标签）、登录区分 `purpose`、换出口后的重登记为 `egress_switch`、registry 发布区分 `kind`、重启后立即有 `master_data_version_info`、syncer 与中继埋点、鉴权结果计数、router 标签去重 | #210 |
| 版本身份 | 发布与采纳 owner 身份合成一次写入（`PublishedAdopting`），中断不会留下新身份配旧数据；快照先写；文件回读不让请求头倒退；每区服共享一个实例 | #208 |
| master 流水线 | Nuverse dump 键只看 cdnVersion；生产者只重写内容变化的文件；git 推送失败后的对账按退避重试（1 分钟起翻倍，最多 30 分钟） | #208 |
| 紧凑导出 | JP、EN 的 syncer（registry）新增 `compactCostume3ds.json`（整表按列编码，JP 58.6 → 8.4 MB）；`compactCards.json`、`compactGachas.json` 扩展到 EN。原表不变，JP 已有的两个导出逐字节不变。格式见 [compact-catalog-exports.md](compact-catalog-exports.md) | #216 |
| DDL | `master_tables.sql` 改为分步执行的 psql 脚本（先出计划、`dry_run`、逐条事务、并发建索引、删除被取代的唯一索引、全部标识符加引号、会话 advisory lock）；`master_ingest` 忽略尚未生效的唯一索引 | #211 |
| 客户端 | decoded 路径读不到 body 的拒绝按状态码归类；拒绝 body 最多读 10 秒；登录闸门关闭时版本检查立即失败；协议 golden 覆盖 master 下载 | #212 |
| 鉴权 | 两种鉴权的 `leeway_secs` 可配置；Hydra 不透明 token 可选用 introspection（默认关闭，带并发上限、合并请求、分开缓存） | #212 |
| 依赖 | 19 个 minor/patch 更新（同 #203） | #207 |

## 2. 有意的行为变化

- **只在切换配置后生效：** TW/KR/CN 把 `nuverse_schema_bundle_path` 指向
  `Data/structures/6.4.0-r2/nuverse_schema_bundle.json` 后，`billingShopItemRandomBoxGroups`
  变为带字段名的对象，`cardCostume3ds` 每行多出 `isInitialObtainHair`。registry 会重新发布这两张表。
- **指标：** `haruki_sekai_api_lock_*`、`haruki_sekai_login_*_total`、
  `haruki_sekai_registry_publishes_total` 多了标签。按 `region` 聚合的查询不受影响；
  假定每个区服只有一条序列的面板/告警需要加聚合。值为 0 的 `_info` 样本不再输出
  （旧数据版本、被替换的 bundle 的序列会消失）。
- **中继 `/metrics`：** 只接受 `backend.internal_tokens.metrics`，没配置时返回 404；
  从不接受旧的全能 `internal_token` 或中继 token。连接后不发任何数据就关闭的 TCP 探测计为
  `relay_tunnels_total{result="closed"}`。
- **请求头不倒退：** 落后进程写的版本文件不再把 data/asset 请求头改回旧值；
  登录拿到的版本仍会直接生效（游戏回滚最多多一次 426）。
- **Nuverse dump 键：** 升级后第一次完整 dump 会被当作新的一次。只有当那次 dump 重新下载同一个
  CDN 包时，表才可能比原规则早一个 dump 被清理；只发生一次。
- **producer 写文件：** 内容未变的表保持原 mtime。
- **registry 多出文件：** JP 的 manifest 和 git 镜像多一个 `compactCostume3ds.json`，EN 多三个
  `compact*.json`。升级后的第一次轮询就会补写，`contentHash` 随之变化一次，`dataVersion` 不变。
- **git 对账：** 开了 git 的 producer 也会在版本未变时补推送；推送失败后按退避重试，
  registry/syncer 不再每次轮询都重试（`/health` 的 `gitPending` 不变）。
- **客户端错误归类：** 有状态码但 body 中途断开的拒绝，按状态码处理（503 维护、403 恢复），
  不再记为网络错误。
- **DDL 执行方式：** 需要 psql 10+，不能在单事务里执行（禁止 `-1`），角色需要 TEMPORARY 权限
  （PUBLIC 默认有）。先 `-v dry_run=on` 看计划。

## 3. 新的可选配置

| 键 | 默认 | 说明 |
|---|---|---|
| `auth.simple_jwt.leeway_secs` | 60 | 0–3600 |
| `auth.hydra.leeway_secs` | 60 | 0–3600 |
| `auth.hydra.introspection.enabled` | false | 不透明 token 走 RFC 7662 introspection |
| `auth.hydra.introspection.url` / `token`（或 `_env` / `_file`） | — | 端点与 admin bearer |
| `auth.hydra.introspection.timeout_secs` / `cache_secs` / `cache_max_entries` | 5 / 60 / 10000 | |
| `auth.hydra.introspection.max_concurrent` | 16 | 同时进行的 introspection 上限 |
| `auth.hydra.introspection.token_prefix` | 空 | 例如 `ory_at_`；不匹配的不透明 token 本地拒绝 |
| `backend.internal_tokens.metrics`（中继节点） | — | 中继 `/metrics` 的 token；不配置则 404 |

## 4. 升级与上线

1. 先在一台节点上部署，确认 `/health` 正常、日志没有新的配置问题，再按 standby →
   主控 API → registry → ingest → 中继的顺序推进（与 7.0.0 相同，见 7.0.0 文档第 7 节）。
2. 切换 6.4.0-r2：把 `Data/structures/6.4.0-r2/` 放进挂载的 `Data/structures`，TW/KR/CN 的
   `nuverse_schema_bundle_path` 改指向它，随本次重启生效。master 生产者下一次 dump 时发布两张表的新内容。
3. registry 有内存上限时，先在 EN 的 git worktree 里设好 pack 内存限制，再升级：git 默认设置下，
   EN 一次推送的内存峰值本来就有约 710 MB，多三个大文件后约 750 MB；设好后约 250 MB
   （[说明与命令](compact-catalog-exports.md#memory-of-the-git-push)）。
4. 需要中继指标时，在中继配置加 `backend.internal_tokens.metrics`。
5. 有新的唯一键时才需要跑 DDL；先 `dry_run`，按计划里的 "new ingest key" 行评估整表重写。
   部署新的 `master_ingest` 先于（或同时于）DDL。

**回滚：** 镜像换回 7.0.0 即可；`nuverse_schema_bundle_path` 改回 `6.4.0`。7.1.0 没有改变
磁盘格式或节点间协议，7.0.0 能读 7.1.0 写出的所有文件。7.0.0 不认识的 `compact*.json` 会在该区服
下一次同步 bundle 时、发布之前被清理。关了 `prune_stale`，或被 `prune_max_files`、`prune_min_ratio`、
`prune_protect` 拦下时不会清理：回滚后请确认它们已消失，否则手动删除，以免与更新后的原表不一致。

## 5. 仍未处理

- `client::VersionState` 仍被 registry 经由 syncer 使用（边界测试已钉住这一条）；迁出需要单独重构。
- session token 只在内存；主控重启必然全量登录。

## English

7.1.0 closes the 7.0.0 review follow-ups (#202). The HTTP contract, the node-to-node protocol and
existing config files are unchanged. Every new setting is optional and defaults to 7.0.0 behaviour.

- **Nuverse schema (#205, #209):**
  - A new `Data/structures/6.4.0-r2` set restores `billingShopItemRandomBoxGroups` and
    `cardCostume3ds.isInitialObtainHair`. Every other file is byte-identical to 6.4.0. It applies
    only when a region's `nuverse_schema_bundle_path` points at it.
  - The unmapped-table warning now counts only positional tables.
  - Directory mode is safe to turn on.
- **Relay (#206, #210):**
  - Listening on `0.0.0.0` inside a container is accepted.
  - The relay serves `/metrics`, authenticated only by `backend.internal_tokens.metrics`.
- **Metrics (#210):**
  - Lock waits on every path, with `purpose` labels.
  - A login `purpose` label, and a relogin after an egress switch is recorded as `egress_switch`.
  - Registry publishes carry a `kind` label.
  - `master_data_version_info` is set from the version file at start.
  - Sync, relay and auth now have metrics.
  - Router labels are unique.
  - Existing series gain labels: aggregate by `region`.
- **VersionState and master pipeline (#208):**
  - Publish and owner adoption are a single write. The snapshot is written first.
  - A file reread never moves a data/asset header backwards.
  - The Nuverse dump key is the cdnVersion.
  - Unchanged tables keep their mtime.
  - Git reconciliation backs off after a failed push.
- **Compact exports (#216):**
  - The JP and EN syncers (the registry) also write `compactCostume3ds.json`, the whole table as columns. JP goes from 58.6 to 8.4 MB.
  - `compactCards.json` and `compactGachas.json` now exist for EN too. The JP ones keep their bytes, and so does every original table.
  - The first poll after the upgrade writes them. `contentHash` changes once and `dataVersion` does not.
  - If the registry has a memory limit, first set git's pack limits in the EN worktree ([why and how](compact-catalog-exports.md#memory-of-the-git-push)).
  - See [compact-catalog-exports.md](compact-catalog-exports.md) for the format.
- **DDL (#211):**
  - The master DDL is a planned, phased psql script, with `dry_run`, concurrent index builds and an advisory lock. It needs psql 10+ and must not run with `-1`.
  - `master_ingest` ignores unique indexes that are not yet valid.
- **Client and auth (#212):**
  - A rejection whose body cannot be read is classified by its status code.
  - Rejection bodies are read for at most 10 s.
  - Leeway is configurable for each auth method.
  - Opt-in RFC 7662 introspection for opaque Hydra tokens, with a concurrency cap, single-flight and separate caches.
- **Dependencies (#207):** 19 minor/patch updates.

**Rollback:** redeploy 7.0.0 and point `nuverse_schema_bundle_path` back at `6.4.0`. 7.1.0 changed
no on-disk format and no node-to-node protocol. 7.0.0 prunes the `compact*.json` files it does not
know with the region's next bundle sync, before publishing. They stay when `prune_stale` is off or a guard (`prune_max_files`, `prune_min_ratio`, `prune_protect`) keeps them: check after a rollback and delete them by hand if needed.
