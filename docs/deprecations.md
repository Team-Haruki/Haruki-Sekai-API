# Deprecations

The features below still work exactly as before. A binary that uses one logs it
once at startup, as a warning that names the setting and links the section of
this page that explains the replacement:

```text
WARN Deprecated: master_database.enabled: the in-sync master ingest is deprecated; run the master_ingest binary instead (...) (removed in the next major version; migration: https://github.com/Team-Haruki/Haruki-Sekai-API/blob/main/docs/deprecations.md#in-sync-ingest-and-run_ingest)
```

A deprecation is not a config problem: `strict_config: true` does not refuse to
start because of one (`Config::deprecations`, `src/config/deprecations.rs`).
**Every feature listed here is deprecated since 7.0.0 and removed in the next
major version, 8.0.0.** Migrate before upgrading to it. (The warning says "the
next major version": from 7.x that is 8.0.0.)

| Feature | Switched on by | Warned by | Replacement |
|---|---|---|---|
| In-sync ingest | `master_database.enabled: true` | `haruki-sekai-api`, `master_registry` | `master_ingest` (registry or `ingest.source: local`) |
| `run_ingest` | running the binary | `run_ingest` | `master_ingest` with `ingest.source: local` |
| Registry file state | `registry.state_dsn` empty | `master_registry` | `state_dsn`: PostgreSQL, or SQLite on a single node |
| Registry fs blob store | `registry.blob_store: fs` (the default) | `master_registry` | `registry.blob_store: pg` (in the state database, PostgreSQL or SQLite) |
| Producer git push | `git.enabled: true` on an API node whose region runs the master producer or the syncer | `haruki-sekai-api` | `master_registry` pulls the region and pushes |

Why: none of these paths runs in the project's own deployment any more, and each
one duplicates a maintained path. Fixes made on the maintained path have not
always reached the duplicate (a bounded prepared-statement cache, the version
headers after a sync), so keeping both means shipping known gaps. Removing them
in a major version, after a release that warns, gives users of the library and
the binaries time to move.

## In-sync ingest and run_ingest

**What.** With `master_database.enabled`, the master producer, the syncer and
the registry ingest every master file into `master_database` after each
publish (`ingest_engine.rs`): per file, they delete the region's rows of its
table and insert the file's rows. `run_ingest` runs the same engine once over
every enabled region's `master_dir`.

**Replacement.** The `master_ingest` binary
([part B of the registry design](master-registry-storage-and-ingest.md#b-registry-driven-ingest-with-multiple-database-targets)).
It writes only files whose content or mapping changed (upsert, then delete the
stale keys), never goes back to an older `dataVersion`, refuses a file that
would lose more rows than `min_ratio` allows, clears a removed table only after
two consecutive versions without it, writes several databases at once and
reports per target on `/health` and `/metrics`. Its target tables and columns
are the same `schema_info.json` tables the in-sync ingest writes; the rows are
the same (a test compares both paths table by table), except the serial `id`
column.

**Limit.** `master_ingest` targets must be **PostgreSQL**. If you ingest into
MySQL or SQLite with `master_database`, there is no drop-in replacement yet:
please open an issue before 8.0.0.

### With a registry

If you run `master_registry` with `blob_store: pg`, give `master_ingest` the
registry:

```yaml
backend: {}
ingest:
  registry_url: "http://127.0.0.1:9998"
  listen: "127.0.0.1:9997"
  webhook_token: "a-long-random-token"
  targets:
    - name: main
      dsn: "postgres://haruki:sekai@localhost:5432/master_data"
      regions: [jp, en, tw, kr, cn]
```

and add it to the registry's `registry.subscribers` (url
`http://127.0.0.1:9997`, token = `webhook_token`) so a publish triggers it at
once (the `reconcile_cron`, every 5 minutes by default, catches anything
missed).

### Without a registry (single node)

`ingest.source: local` reads this node's master directories instead: for every
region a target ingests, `servers.<region>.master_dir` (the `*.json` files) and
`servers.<region>.version_path` (the versions) from the same config file. Run
`master_ingest` with the config file the API uses:

```yaml
servers:
  jp:
    master_dir: "./Data/master/jp"   # already set for the master producer
    version_path: "./Data/versions/jp.json"
ingest:
  source: local
  listen: "127.0.0.1:9997"
  webhook_token: "a-long-random-token"
  reconcile_cron: "0 */5 * * * *"
  targets:
    - name: main
      dsn: "postgres://haruki:sekai@localhost:5432/master_data"
      regions: [jp]
```

Both settings are required for every region a target ingests.

Each run builds the directory's manifest the way the registry would (every
`*.json` with its SHA-256; digests are cached by mtime and size, so an unchanged
file is not hashed again) and ingests the files that changed. A region whose
directory holds no `*.json` yet is skipped (`region not published`) until it
does.

The producer (and the syncer) writes a new version straight into this
directory, one table at a time, then deletes stale tables, and writes the
version file last. A run therefore only reads a **settled** directory: no
`*.json` newer than the version file, and the version file unchanged while the
manifest was built. Otherwise the run reads nothing and its outcome is
`waiting` (with the reason; `/health` stays `ok`) until the next trigger:

- while an update is being written, and
- after an update that failed part-way (the directory then mixes two versions),
  until an update completes.

A file that changes after the manifest was taken (an update starts during the
run) is caught when it is read: the run restarts from a new manifest, which is
`waiting` until the update completes.

Add the ingester to the producer's notify list
(`servers.<region>.master_sync.notify`, url `http://127.0.0.1:9997`, token =
`webhook_token`): each completed version is then ingested at once, and the
`reconcile_cron` only catches what a notify missed.

Limits of the settle check, which compares file times:

- Do not copy master files into the directory with their original times
  (`cp -p`, `rsync -a`) after the version file: write the version file last.
- The in-sync ingest's retry (`master_database`, deprecated) rewrites the files
  without rewriting the version file, so the directory stays `waiting` until the
  next version. Do not run both on one node.
- A version-file write that is not a new master version (an app-identity push)
  in the middle of an update makes the half-written directory look settled for
  that moment. The run that the completed update notifies ingests the complete
  version.

### Switching over

1. Start `master_ingest` against a **copy** of the master database, wait until
   its `/health` shows every region `ingested` or `upToDate`, and compare it with
   the live database if you want to be sure.
2. Set `master_database.enabled: false` on every node that ingests (the API, the
   registry), restart them, and point the ingester's target at the live
   database. Never let both paths write the same database (`master_ingest`
   warns when `master_database.dsn` is one of its targets).
3. The first run against a database the in-sync ingest filled rewrites every
   file once (there is no ingest state yet) and compares each file's row count
   with the table's live rows, so a truncated file cannot empty a table.

`run_ingest` users: `master_ingest` is a service, not a one-shot. Run it, or
start it, wait until `/health` reports every region, and stop it.

Rollback: stop `master_ingest` and set `master_database.enabled: true` again.
The in-sync ingest deletes and reinserts each table's rows, so nothing needs
undoing.

## Registry file state and fs blob store

**What.** Without `registry.state_dsn`, `master_registry` keeps its state
(current manifests, snapshots, publish history, app-identity overrides,
music_metas pointers) in JSON files under `state_dir`. With
`registry.blob_store: fs` (the default) it serves master file content from the
master directories, so `blob/{sha256}` of an older snapshot disappears with the
next publish (`master_ingest` refuses such a registry).

**Replacement.** A state database with the content in it. The `pg` blob store
means "in the state database", whichever database that is:

- Several nodes, or production: PostgreSQL.
- A single node: one SQLite file, no server to run:

  ```yaml
  registry:
    state_dsn: "sqlite://./Data/registry/state.db?mode=rwc"
    blob_store: pg
  ```

On the first start with an empty database the registry imports the JSON state
files once (and leaves them in place), then stores the content of the current
manifests and the retained snapshots in the background; reads fall back to the
master directories meanwhile. Run exactly one registry per state database.
Rolling back is described in
[the registry design](master-registry-storage-and-ingest.md#rollback) (content)
and `AGENTS.md`, "Master Registry" (state).

## Producer git push

**What.** With `git.enabled` on an API node, the master producer (an `owner` or
`remote_producer` region) commits and pushes its master directory after every
new version, inside its publish pipeline. A `syncer` region (one that pulls the
owner's bundle with `master_sync.source_url`) runs the same pipeline and pushes
the same way, so it is deprecated with it.

**Replacement.** `master_registry` owns git: it pulls the region from the
producing node, writes it into its own worktree, commits (signed if you
configure it) and pushes, and retries a failed push at the same version. On the
registry node:

```yaml
git:
  enabled: true
  # username, email, password, sign_commits, ... as before
servers:
  jp:
    master_dir: "/data/master/jp"        # the registry's git worktree
    version_path: "/data/versions/jp.json"
    master_sync:
      source_url: "http://<api-node>:9999"
      source_token: "<the API node's internal_tokens.master_read or internal_token>"
```

For a `syncer` region, `source_url` may also be the owner the API node syncs
from.

On the API node set `git.enabled: false` and add the registry to
`servers.<region>.master_sync.notify` (url `http://<registry>:9998`, token = the
registry's `registry.token`) so it pulls each new version at once.

## Release-notes draft

The deprecation part of the 7.0.0 release notes, which ship the warnings
([release-7.0.0.md](release-7.0.0.md) has the whole release; English is the
release-notes language, the Chinese text is for the announcement channel).

### English

**Deprecated (removed in 8.0.0)**

- The in-sync master ingest (`master_database.enabled`) and the `run_ingest`
  binary: use `master_ingest`. It can now read a node's master directories
  directly (`ingest.source: local`), so single-node setups no longer need a
  registry.
- Registry state in JSON files (empty `registry.state_dsn`) and the `fs` blob
  store: use a state database with `blob_store: pg`. A SQLite file works for a
  single node.
- Git push from an API node (`git.enabled` on an API node whose region produces
  master data or syncs it from the owner): let `master_registry` pull the region
  and push.

Each of these still works as before and logs one startup warning with a link to
the migration guide (`docs/deprecations.md`); `strict_config` does not refuse
them.

**Added**

- `master_ingest`: `ingest.source: local` ingests from
  `servers.<region>.master_dir` and `version_path` without a registry. It reads
  a directory only between master updates (outcome `waiting` meanwhile).

**Library (Rust crate)**

- `Ingester` has a `source: IngestSource` field instead of `registry:
  RegistryClient`. `Ingester::registry()` (deprecated) returns the registry
  client of a registry source; `check_registry()` is kept as an alias of
  `check_source()`.

**Removed**

- Unused dependencies `opendal` and `figment`, and tower-http's unused `cors`
  feature (69 fewer crates to build).

### 中文

**弃用（8.0.0 删除）**

- in-sync master 入库（`master_database.enabled`）和 `run_ingest` 程序：请改用
  `master_ingest`。它现在可以直接读取本节点的 master 目录（`ingest.source: local`），
  单节点部署不再需要 registry。
- registry 状态存 JSON 文件（`registry.state_dsn` 为空）和 `fs` 内容存储：请改用状态
  数据库并设置 `blob_store: pg`。单节点可以用一个 SQLite 文件。
- API 节点的 git 推送（产出 master 数据或从 owner 同步 master 数据的 API 节点上
  `git.enabled`）：请让 `master_registry` 拉取该区服并推送。

以上功能目前行为不变，启动时各打印一次警告并附迁移说明链接（`docs/deprecations.md`）；
`strict_config` 不会因此拒绝启动。

**新增**

- `master_ingest`：`ingest.source: local` 无需 registry，直接从
  `servers.<region>.master_dir` 和 `version_path` 入库；只在两次 master 更新之间读取
  目录（更新进行中结果为 `waiting`）。

**库（Rust crate）**

- `Ingester` 的 `registry: RegistryClient` 字段改为 `source: IngestSource`。
  `Ingester::registry()`（已弃用）返回 registry 来源的客户端；`check_registry()`
  保留为 `check_source()` 的别名。

**移除**

- 未使用的依赖 `opendal`、`figment` 以及 tower-http 未使用的 `cors` feature（少编译
  69 个 crate）。
