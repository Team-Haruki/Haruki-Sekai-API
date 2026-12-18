# Configuration: loading, secrets, region roles and startup checks

Every binary (`haruki-sekai-api`, `master_registry`, `master_ingest`, `egress_relay`, `run_ingest`)
reads one YAML file: `CONFIG_PATH`, default `haruki-sekai-configs.yaml` in the working directory.
`haruki-sekai-configs.example.yaml` documents every setting. This page covers what happens to the
file at startup (`src/config/`).

## Loading

1. The file is parsed into the typed config exactly as before (same deserializer, same values,
   same error messages with line and column). A parse error stops the start.
2. Keys that no setting reads (typos, keys of another version, the old Go server's `ssl`,
   `access_log`, ...) are collected with their dotted path (`servers.jp.upstreams.0.prioirty`)
   and logged as a warning after logging starts:

   ```text
   Config key backend.ssl is not a setting haruki-sekai-api reads; it is ignored (...)
   ```

   They are never refused, also not with `strict_config`. The body of an external
   `account_provider` (an internally tagged block serde_ignored cannot see into) lists its own
   unknown keys (`servers.cn.account_provider.token_flie`); a `kind: local` block cannot, so keys
   next to `kind: local` go unreported.
3. Secret indirections (`X_env`, `X_file`, below) are resolved. Only a file that has an
   indirection key is read a second time for it (untyped); a file without one is exactly the
   typed parse. Neither read refuses a repeated key (the typed parse keeps the last one, and so
   does the indirection lookup).
4. Each binary runs the startup check for itself (`ConfigFile::startup_check(Program)`): the API
   logs every region's roles, then every binary warns once about each deprecated feature it runs
   (below) and logs its config problems.

## Secrets: `X_env` and `X_file`

Every secret field `X` may be given inline (`X: "..."`), as `X_env: "VAR"` (the value of the
environment variable `VAR`) or as `X_file: "/path"` (the file's content without trailing line
breaks, e.g. a Docker or Kubernetes secret). Rules:

- Set only one of `X_env` and `X_file`; both is a load error. A non-empty inline `X` wins over
  them: 6.x never read `X_env` / `X_file`, so a 6.x file that has an inline value and a
  leftover `X_file` keeps meaning what it did. The unused keys are logged as
  `Config key ... is ignored`. An empty inline value (`X: ""`, as in the template) counts as
  unset, so it can stay next to `X_env`.
- An unset or empty environment variable, and an unreadable or empty file, stop the start of a
  binary that reads the setting, with an error naming the setting, the variable or the file,
  never the value. A missing secret must not silently become an empty token: for several
  settings empty means "off" (an empty `sekai_user_jwt_signing_key` runs the API without
  authentication).
- The binaries share one file, so a binary that never reads a setting does not need its secret:
  it leaves the setting unset and logs `Config secret not resolved: ...; master_registry does not
  read this setting, so it stays unset` (also with `strict_config`). Exporting the JWT key only
  into the API's container therefore does not stop `master_registry` started with the same file.
  What each binary leaves to the others (`secrets::reads`; everything else it resolves):

  | Binary | Does not read |
  |---|---|
  | `haruki-sekai-api` | `registry`, `ingest`, `egress_relay` |
  | `master_registry` | `backend.sekai_user_jwt_signing_key`, `auth`, `database`, `redis`, `asset_updater_servers`, `ingest`, `egress_relay`; per region the AES keys, `upstreams`, `egress`, `account_sync`, `master_remote_source` |
  | `master_ingest` | everything but `ingest`, `backend.internal_token`, `backend.internal_tokens.metrics` and `master_database.dsn` |
  | `egress_relay` | everything but `egress_relay` (`backend.internal_tokens.metrics`, its `/metrics` token, is used when it resolves; unresolved it is only a warning and `/metrics` answers 404) |

  Tools that load the file without a binary role (`run_ingest`, `bench_profile`) need every
  indirection to resolve.
- `_env` / `_file` keys next to a field that is not a secret are unknown keys (a warning).

The secret fields (`src/config/secrets.rs`, `visit`; a test pins the list):

| Section | Fields |
|---|---|
| top level | `proxy` |
| `redis` | `password` |
| `git` | `password`, `proxy` |
| `backend` | `sekai_user_jwt_signing_key`, `internal_token`, `internal_tokens.<capability>` |
| `auth` | `hydra.introspection.token` |
| `database`, `master_database` | `dsn` |
| `asset_updater_servers[]` | `authorization` |
| `servers.<region>` | `aes_key_hex`, `aes_iv_hex`, `master_aes_key_hex`, `master_aes_iv_hex`, `upstreams[].token`, `egress[].url`, `account_sync.peers[].token`, `master_sync.source_token`, `master_sync.notify[].token`, `master_remote_source.token` |
| `registry` | `token`, `state_dsn`, `music_metas.proxy`, `subscribers[].token`, `account_nodes[].token` |
| `ingest` | `webhook_token`, `targets[].dsn` |
| `egress_relay` | `token` |

The external account provider already reads its project token indirectly:
`account_provider.token_env` names the variable, and `account_provider.token_file` is the file
alternative (set one of the two). A `kind: external` block with neither key does not load, as
when `token_env` was its only, required, key.

`egress_relay.token` and `ingest.targets[].dsn` may now be left out of the file in favour of
`token_env` / `dsn_env`; an empty value still refuses to start (`egress_relay.token must be set`,
`ingest target <name>: dsn is empty`).

## Region roles (`haruki-sekai-api`)

Each region has two roles on an API node. They come from the settings below, exactly as the API
has always run them, and the startup log shows them:

```text
JP Roles: serve account (inferred), master owner (inferred)
```

| `serve` | when |
|---|---|
| `account` | `enabled: true` and not a standby: logs in with its own accounts (local files or an external `account_provider`) |
| `standby` | `enabled: true`, `account_sync.receive: true` and local accounts: holds the accounts its master pushes, logs in only for its own router's fallback, refuses relays from peers |
| `router_only` | `enabled: false` with `upstreams`: calls go to the upstreams only |
| `none` | `enabled: false`, no upstreams: not served here |

| `master` | when |
|---|---|
| `owner` | `enabled: true`, `enable_master_updater: true` and a `master_updater_cron`: the master producer runs with this node's accounts |
| `remote_producer` | `enabled: false`, `master_remote_source.url`, `enable_master_updater: true` and a cron: the producer runs here on a peer's accounts |
| `syncer` | `master_sync.source_url` set (and no producer): the owner's bundle is pulled |
| `none` | none of the above |

A region may declare its roles (`servers.<region>.serve`, `servers.<region>.master`). In this
release a declaration does not change what the node does: the settings above still decide, and a
declared role that disagrees with them is a config problem (`declared standby, but the other
settings make this region account, which is how it runs: ...`). Declaring the roles a node
already runs documents the intent and makes `strict_config` catch a later edit that silently
changes it.

## Startup checks and `strict_config`

`Config::validate(Program)` lists every problem a binary would run into, at once, each with the
dotted path of its setting. By default each is logged as a warning and the binary starts exactly
as before. With `strict_config: true` (top level) any problem stops the start, listing all of
them; the API checks before it binds or logs in.

Checks per binary:

- **haruki-sekai-api**
  - auth: `database.enabled` without a `dsn`; without `auth.simple_jwt.enabled`, the users
    database without `backend.sekai_user_jwt_signing_key`, or the key without the database (either
    way simple JWT stays off: open mode unless `auth.hydra` is on); `master_database.enabled`
    without a `dsn`. A scheme that is enabled in the `auth` section but cannot work (no key or
    users database for `simple_jwt.enabled: true`; no `issuer`, a bad URL, no restriction on the
    tokens, an unknown algorithm for `hydra`; a `leeway_secs` above 3600 for either) is not a
    problem but a startup error, `strict_config`
    or not (`Config::auth_settings`, [auth.md](auth.md))
  - roles: a declared `serve` / `master` that disagrees with the settings
  - a standby that also runs the master producer (every run logs in with the pushed accounts)
  - a region that both produces master data and pulls it (`master_sync.source_url`)
  - an invalid `master_updater_cron` on a running producer, or `master_sync.poll_cron` on a syncer
    (parsed exactly like the scheduler: 6 fields with seconds)
  - a producer or syncer without `master_dir` / `version_path`
  - a standby without an upstream ranked above itself (priority below `local_priority`), or with
    `account_sync.peers`
  - `account_sync.receive` with an external `account_provider` (no effect). (A
    `master_remote_source.url` next to `enabled: true` is no problem: the remote-account producer
    takes over when the region's client fails to start.)
  - an enabled region without `api_url`, with an invalid AES key/IV pair (also the optional master
    pair), or without `account_dir` for local accounts; a remote producer's AES pair
  - an external account provider on a region that does not support one, without a valid
    `base_url`, a `group`, distinct nonempty `account_keys`, or exactly one of `token_env` /
    `token_file`
  - `nuverse_schema_bundles_dir` on JP/EN (ignored: CP regions restore nothing with a bundle);
    on TW/KR/CN regions that load their bundle (a client or a remote producer), a bundles
    directory (that key, or a `nuverse_schema_bundle_path` naming a directory) that cannot be
    read or holds no bundle set (the region would not start; [nuverse-schema-guide.md](nuverse-schema-guide.md))
  - a node-to-node URL (upstreams, egress routes, account and master sync peers, remote source)
    that is `http://` to a public IP literal: its token travels in clear (host names are not
    judged)
  - an upstream or remote source that points at this node's own standby (`account_sync.peers`;
    before this release a separate startup warning with the same wording)
- **master_registry**: `master_database.enabled` without a `dsn`; `blob_store: pg` without
  `state_dsn`; an invalid `music_metas.cron`; `subscribers` / `account_nodes` in clear to a public
  IP; for every region with `master_sync.source_url`: `master_dir`, `version_path`, `poll_cron`
- **master_ingest**: no `ingest` section; an invalid `reconcile_cron` (trimmed, as the timer reads
  it; blank disables the timer); with `source: registry` (the default) an empty `registry_url`;
  with `source: local` a `registry_url` (ignored) and every region a target ingests without
  `servers.<region>.master_dir` or `version_path`
- **egress_relay**: no `egress_relay` section; a `listen` that is not an `ip:port` on a private
  address (loopback, RFC 1918, 100.64.0.0/10 tailnet, link-local, IPv6 ULA); an empty `token` or
  `allow_hosts`. In a container (`/.dockerenv` or `/run/.containerenv` exists) `0.0.0.0` / `::`
  is accepted: there the runtime's port mapping decides the address, so publish the port on a
  private address only (`<private ip>:9996:9996`); the relay logs that reminder at start

Private means loopback, RFC 1918, CGNAT 100.64.0.0/10 (tailnet), link-local and IPv6 unique-local
(fc00::/7, tailnet) addresses.

### Deprecated features

`Config::deprecations(Program)` (`src/config/deprecations.rs`) lists the deprecated features a
binary runs with the config; each is logged once at startup as

```text
Deprecated: <setting>: <what replaces it> (removed in the next major version; migration: <link>)
```

| Binary | Deprecated when |
|---|---|
| `haruki-sekai-api` | `master_database.enabled` (in-sync ingest); `git.enabled` while a region runs the master producer or the syncer (`owner`, `remote_producer` or `syncer`) |
| `master_registry` | `master_database.enabled`; `registry.state_dsn` empty (file state); `registry.blob_store: fs` |
| `run_ingest` | always (the binary itself) |

A deprecation is not a problem: it never counts toward `strict_config`, and the feature works as
before until the next major version (8.0.0). `docs/deprecations.md` explains each replacement. No
production node uses any of them (a test checks the configs in `src/testdata/config/`).

### Rolling out `strict_config`

1. Deploy the release and read each node's startup log: `Config problem: ...` lines and the
   closing `N config problem(s) found` line, plus `Config key ... is ignored` lines.
2. Fix every problem (or accept it knowingly) and drop unknown keys.
3. Set `strict_config: true` on that node; from then on an edit that introduces a problem fails
   the restart instead of running degraded.

`src/testdata/config/` holds production-shaped configs (primary, standby, registry, ingest,
relay) reconstructed from the 2026-12-17 audit with placeholder values; a test requires zero
problems and zero unknown keys for each, and for the example config (apart from the empty JWT
signing key it ships, which the API reports: the template starts without any variable exported).
