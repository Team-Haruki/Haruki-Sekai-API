# AGENTS.md — AI Agent Guidelines for Haruki Sekai API

## Project Summary

Haruki Sekai API is a Rust service that proxies encrypted API calls to regional game servers of "Project Sekai: Colorful Stage". It manages multi-region game accounts, auto-updates master data, and serves a REST API for HarukiBot.

## Repository Structure

A Cargo workspace: the root package `haruki-sekai-api` (the `haruki_sekai_api` lib and every
binary) plus leaf crates under `crates/` (see "Workspace" under Key Concepts). A plain
`cargo build` / `cargo test` / `cargo clippy` at the root covers every member
(`default-members`).

```
Cargo.toml                 – [workspace] (members, shared [workspace.package] and
                             [workspace.dependencies], release profile) + the app package
crates/
  sekai-core/              – Domain types every role shares; no client, HTTP or DB deps:
    region.rs              – ServerRegion and ServerRegion::ALL (the one all-regions list),
                             ProtocolFamily (Cp / Nuverse) and ServerRegion::family
    version.rs             – VersionInfo (version file), AppInfo, AppIdentity,
                             compare_version / cmp_version, effective_app_version
    manifest.rs            – MasterManifest(+File), manifest_content_hash (contentHash
                             formula), file_sha256 + digest cache, build_master_manifest,
                             build_master_tar, BUNDLE_VERSION_ENTRY, MasterUpdatedNotice
    fs.rs                  – write_file_atomic, is_safe_path_component, FILE_STREAM_CHUNK
    tables.rs              – BUILTIN_PROTECTED_TABLES
    secret.rs              – token_matches (constant-time bearer comparison)
    error.rs               – CoreError (maps onto AppError), ErrorKind (/internal kind strings)
  sekai-crypto/            – SekaiCryptor (AES-128-CBC + MessagePack), DecryptReader,
                             msgpack -> ordered JSON; its Error maps onto AppError
  sekai-http/              – Shared by every listening binary:
    server.rs              – HTTP/1 accept loop: TCP keepalive, header-read (idle)
                             timeout, graceful shutdown; `serve_all` (several listeners,
                             one shutdown); `reserve` (bind now, listen after startup);
                             `shutdown_signal` (Ctrl-C or SIGTERM)
    logging.rs             – Tracing setup, custom console formatter; events inside a span
                             inherit its region/user and fields
    telemetry.rs           – Prometheus recorder install, token-gated GET /metrics router
    bootstrap.rs           – Config path (CONFIG_PATH) and YAML loading
    coalescer.rs           – RequestCoalescer<V> (single-flight)
    swr.rs                 – Stale-while-revalidate cache entry format (`<ms>|<json>`)
    tests/                 – http_server.rs (idle close, long streamed responses, graceful
                             shutdown, serve_all, reserve), shutdown_signal.rs (SIGTERM,
                             own process)
  sekai-internal/          – The node-to-node /internal protocol (docs/internal-protocol.md):
    dto.rs                 – Every /internal body (requests, envelopes, typed results),
                             decode_master_version (bare file or error envelope)
    paths.rs               – Every /internal path; ENDPOINTS: method, route, Capability
    auth.rs                – Capability, CapabilityTokens (backend.internal_tokens),
                             InternalAuth (capability token + legacy internal_token),
                             RequireCapability tower layer (runs before body extraction)
    client.rs              – InternalClient: the only way a node calls a peer's /internal
                             (bearer, x-haruki-internal-proto header, typed CallError)
    gate.rs                – GateReason (identity / route) and GATE_HEADER (x-haruki-gate):
                             the login gate verdict on a relayed call's error envelope
    tests/client.rs        – The client against a stand-in peer (sent bytes, every reply shape)
  sekai-schema/            – Master schema conventions shared by tools/schemagen and the ingest;
                             no dependencies (tools/schemagen builds it with its own lock file):
    naming.rs              – The one table plural rule, both directions: pluralize (model
                             alias -> table), table_lookup_keys / stem_candidates /
                             resolve_stem (master file stem -> table, MasterSchema)
src/
  main.rs                  – App bootstrap (config, public + optional internal listener,
                             graceful shutdown)
  lib.rs                   – Public modules, AppState struct, RequestCoalescer alias
  config.rs                – YAML config structs with serde defaults (docs/configuration.md)
  config/
    auth.rs                – Config::auth_settings: the `auth` section resolved (simple JWT
                             derived from the legacy fields when not switched; enabled but
                             unusable = startup error), AuthSettings / HydraSettings
    load.rs                – Config::load / load_file(Program) / from_yaml: the typed parse,
                             the keys no setting reads (ConfigFile::unknown_keys, via
                             serde_ignored, plus the external account_provider's own)
    secrets.rs             – `X_env` / `X_file` indirection for every secret field (`visit`
                             lists them; `reads`: which binary reads which; `Raw`: the
                             untyped read that accepts repeated keys)
    roles.rs               – ServeRole / MasterRole: a region's roles inferred from the legacy
                             fields (what the API runs), declared `serve` / `master`
    validate.rs            – Config::validate(Program) (every problem, with its path),
                             ConfigFile::startup_check (logs; strict_config fails the start)
    deprecations.rs        – Config::deprecations(Program): the deprecated features a binary
                             runs (Deprecated: setting, message, docs/deprecations.md anchor);
                             logged once by startup_check, never a problem
  auth.rs                  – Public API auth (docs/auth.md): Authenticator trait, Auth
                             (header dispatch, open mode, /health `auth`), AuthUser
  auth/
    simple_jwt.rs          – SimpleJwtAuthenticator: x-haruki-sekai-token, HS256, users DB
                             grants, Redis cache, exp only when present
    hydra.rs               – HydraAuthenticator: Authorization: Bearer JWT access tokens (iss,
                             exp, nbf, aud, required scopes, per-region scope)
    introspection.rs       – Introspector: opaque tokens asked about at the issuer's RFC 7662
                             endpoint (`auth.hydra.introspection`, off by default), answers
                             cached under the token's SHA-256
    jwks.rs                – JwksStore: the issuer's signing keys (timeout, scheduled and
                             unknown-kid refresh, rate limit, single flight, disk cache)
    test_keys.rs           – Test-only RSA / EC keys generated in-process, their JWKS
    tests.rs               – Dispatch, Hydra validation and JWKS tests (local fake issuer)
  error.rs                 – AppError enum (thiserror), HTTP status mapping, IntoResponse
  image_cache.rs           – Single-flight (+ 60 s memory for content-hashed paths) for the public image routes
  utils.rs                 – retry_async(), CachedResource<T>
  crypto.rs                – Re-exports `sekai-crypto` at the old `crypto::` paths
  ingest_engine.rs         – Bulk JSON→DB ingestion using schema_info.json (the in-sync path,
                             deprecated; its value conversion is shared with ingest/);
                             `MasterSchema` (table map, file→table resolution) shared with ingest/
  ingest/                  – Registry-driven multi-target ingest (`master_ingest` binary):
    mod.rs                 – Ingester: targets, its source, coalesced per-region triggers,
                             cron reconcile
    source.rs              – ManifestSource / BlobSource: where a run reads (RegistryClient,
                             or LocalSource: `ingest.source: local`, this node's master_dir);
                             IngestSource (the configured one)
    run.rs                 – One region run: state diff, fetch+parse each changed file once,
                             fan-out to per-target writer tasks, checks, commit
    target.rs              – Per-target SQL: state tables, advisory lock, introspection,
                             mapping hash, staged upsert/delete of a file, raw rows
    registry_client.rs     – current / blob fetch with retries and streamed SHA-256 check;
                             BlobReader (a streamed body or a verified local file)
    http.rs                – /health, publish webhook, allow-shrink
  telemetry.rs             – Prometheus metrics: every metric name and its emit helper
                             (docs/metrics.md), `install` (buckets + build info) over
                             `sekai_http::telemetry`
  test_support.rs          – Test-only helpers shared across modules (fake Redis, fake peer
                             node, bare AppState)
  relay.rs                 – Egress relay (`egress_relay` binary): token-gated CONNECT
                             tunnel to allowlisted game hosts, plus bearer-gated
                             `GET /metrics`; nothing else
  upstream.rs              – RegionRouter: multi-upstream routing with priority-ordered
                             targets (local client + remote Haruki nodes), circuit breakers,
                             per-target status for /health
  api/
    routes.rs              – Axum routers: `create_router` (health, image, protected API, and
                             internal routes + /metrics unless `backend.internal_listen`),
                             `create_internal_router` (internal routes + /metrics only)
    apis.rs                – Handler functions (profile, system, ranking proxies)
    middleware.rs           – Auth layer of the authenticated routes: `AppState::auth`
                             (`crate::auth::Auth`), refusals as the API error body
    image.rs               – Image/blob proxies (MySekai, housing/profile-card
                             thumbnails, custom music score) via RegionRouter; the public
                             (no-auth) routes go through `RegionRouter::get_public_image`
    internal.rs            – Node-to-node /internal/* handlers (sekai-api relay, login probe,
                             game byte stream, master version/bundle, update webhook,
                             app-identity push, egress status/switch, account
                             push) and the standby role guard; DTOs, paths and auth are
                             `sekai_internal`'s, the token check is a route layer in
                             routes.rs. The manifest and bundle helpers it serves live in
                             `sekai_core::manifest`
    wire_tests.rs          – Golden tests of the /internal wire contract against
                             src/testdata/wire/ (DTOs, envelopes, handler responses), plus
                             capability tokens, auth-before-body and the protocol header
  client/
    context.rs             – RegionContext: a region apart from its accounts (settings,
                             protocol, API and master cipher, schema bundle, default HTTP
                             client, VersionState); a SekaiClient is built on one, the
                             master producer takes one instead of a client
    sekai_client.rs        – SekaiClient: the struct, its construction and accessors; one
                             module per concern below (fields stay private to these;
                             outside the client use the accessors: `region()`, `config()`,
                             `context()`, `cryptor()`, `egress_status()`, ...)
    sekai_client/identity.rs – The identity/cookie headers a call is sent with
    sekai_client/accounts.rs – Session pool: account reloads, account watcher/pollers,
                             session selection
    sekai_client/calls.rs  – One game call through GameTransport (`send_api`, Target) and
                             the decoding of its answer
    sekai_client/login.rs  – Serving login (gate, standby probes), version-check login
                             (`probe_login`), Nuverse login metadata
    sekai_client/failover.rs – Standby probes after route failures, operator switch,
                             failback monitor
    sekai_client/game_api.rs – Game API entry points (decoded GET/POST, raw relay GET)
    sekai_client/images.rs – CP images/blobs, Nuverse photos and housing thumbnails
    sekai_client/tests.rs  – The client's stub-server tests
    sekai_client/tests/protocol_wire.rs – Golden request transcripts of a CP and a Nuverse
                             client (method, path, headers, body digest per request)
    sekai_client/tests/cluster.rs – Fault injection across a primary and a standby node
                             (restart, partition, ping-pong, relogin storm, identity and IP-ban
                             gates), judged by login counts
    sekai_client/recovery.rs – RecoveryDriver<M>: the one recovery state machine for
                             decoded and raw game calls (ResponseMode Decoded / Raw),
                             classify_status (the one game status table), relogin /
                             cookie / 426 recoveries
    protocol.rs            – Protocol trait (Cp, Nuverse; `for_region`): everything that
                             differs between the publisher families (login request/response,
                             version metadata, master source, API paths, images, restore,
                             account format, empty assetHash)
    egress.rs              – EgressPool: per-region egress routes, differential
                             standby probe, login gate (and its GateReason), failback
    login_budget.rs        – LoginBudget: the per-region token bucket rationing relogins
                             (`servers.<region>.login_rate`)
    transport.rs           – GameTransport: the one place a request to the game API host
                             is built and sent (identity + configured headers, device id,
                             session token, token rotation, route-alive report, the
                             per-route request metric)
    account.rs             – CP and Nuverse account types, SekaiAccount trait
    credentials.rs         – CredentialSource: where a region's accounts come from
                             (LocalFiles, PushedSet on a standby, ProviderSource), each
                             owning load/reload, login credential, call decoration and
                             login-failure classification; account file parsing, the
                             pushed-set store (SYNCED_ACCOUNTS_FILE)
    account_provider.rs    – External account provider HTTP client and the per-account
                             Provider credential state (revision, deferral)
    session.rs             – AccountSession with per-account locking: ApiGuard (proof the
                             api lock is held) and LoginGuard (login lock, api lock under it)
    helper.rs              – CookieHelper, VersionHelper (standalone file reader kept for lib
                             users; unused by the service), response body streaming; re-exports
                             the version types and AppError wrappers of the version comparison
    version_state.rs       – VersionState: the single owner of a region's version identity
                             (file, applied state, typed IdentityHeaders on a watch channel);
                             `apply(VersionEvent)` = persist → apply → notify
    version_file.rs        – The version-file writes VersionState performs (app identity,
                             forward-only adoption + adopt_decision, version merge + snapshot)
    token_utils.rs         – JWT / Nuverse token user ID extraction
    nuverse_schema.rs      – Schema-bundle-driven array→dict restoration for Nuverse servers;
                             `unresolved_refs` (names the bundle uses but does not define)
    schema_bundles.rs      – RegionSchema: a Nuverse region's bundle (a fixed file, or a set
                             chosen by data version from a bundles directory, rechosen when
                             the major.minor moves), staleness warning + metrics, one loaded
                             store per file; scan_bundles / select_bundle, BundleManifest
    housing.rs             – MySekai housing thumbnail URL normalisation shared by the
                             housing competition API and thumbnail image routes
  db.rs                    – init_db, init_master_db, init_registry_state_db,
                             init_registry_blob_table, init_redis; the shared PostgreSQL
                             statement-cache bound
  db/entity/               – SeaORM entities: sekai_user, sekai_user_server,
                             registry_state, registry_publish_history, registry_blob
  updater/
    scheduler.rs           – Cron jobs: cookie refresh, master update (local or
                             remote-account), master sync poll; warns that the old
                             app-hash polling settings are ignored
    master.rs              – MasterUpdater: the check (backoff, asset updaters, download)
                             then the publish pipeline; takes a RegionContext and a
                             VersionSource, never a client; `status()` (ProducerStatus)
    master/versions.rs     – What a check calls for (master, assets, version save), the
                             dump identity of a version (prune's two-dump key)
    master/backoff.rs      – VersionBackoff: per-version failure backoff
    master/asset_updater.rs – AssetUpdaterNotifier: asset-updater calls in the background
                             (409 handling, one run per payload, newer supersedes)
    master/download.rs     – Payload download (header/stall/total bounds) and streaming
                             decode under DECODE_GATE
    master/notify.rs       – notify_sync_peers: the master-updated webhook
    master/status.rs       – ProducerStatus / ProducerStatuses: last check, result, error
                             step, failure streak, backoff (for /health and metrics)
    master/tests.rs        – The producer's tests
    publish.rs             – MasterPublisher: the post-download tail the producer and the
                             syncer share, one PublishStep per stage (exports, prune,
                             ingest, version, git, notify); git push state
    master_source.rs       – VersionSource / PayloadSource: where the producer's version
                             check and CP master splits come from (LocalAccounts +
                             SessionSplits on this node's accounts, RemoteMasterSource on a
                             peer's)
    master_fixture_tests.rs – Byte-equality harness of the decoder on private real
                             payloads (`HARUKI_MASTER_FIXTURES_DIR`, docs/master-fixtures.md)
    account_sync.rs        – Master-side account push to standby nodes
                             (`account_sync.peers`): startup, account reload, 10 min
    sync.rs                – MasterSyncer: pull master bundles from an owner node
                             (webhook-triggered, cron fallback), unpack, then the publish
                             pipeline; reconciles git once after startup and retries
                             failed pushes at the same version
    compact.rs             – The syncer's compact JP / EN catalog exports
                             (docs/compact-catalog-exports.md)
    git.rs                 – GitHelper: stage, commit, push by running the `git` CLI
                             (wall-clock timeout, kills the process group on expiry);
                             fetches before every push and refuses to commit when the
                             remote diverged
    master_stream.rs       – Table-by-table streaming decode of a downloaded master
                             payload (rows streamed one at a time)
    prune.rs               – Stale master file pruning after a complete dump/bundle:
                             protect list, ratio + absolute cap guards, producer-side
                             two-consecutive-dumps rule (pending set keyed by the dump's
                             version, outside the worktree)
  registry/
    service.rs             – Registry: per-region pull via MasterSyncer, git push,
                             ingest, per-region manifest publication
    http.rs                – Registry HTTP surface (pointers, digest-addressed blobs and
                             manifests, /health, app identity, subscriber fan-out)
    metas.rs               – music_metas feed (omakase rows injected), with gzip/zstd
                             copies precompressed once per blob
    encoding.rs            – Response compression (gzip/zstd per Accept-Encoding, not
                             bundles) and per-coding ETags (`"<tag>-gzip"`)
    state.rs               – Per-region registry state (manifests, snapshots, history,
                             app identity, metas pointers): JSON files (deprecated), or a
                             database when `registry.state_dsn` is set (one-time file import)
    blobs.rs               – Master file content store (`registry.blob_store`): the
                             master directories (fs, deprecated) or content-addressed zstd
                             blobs in `registry_blobs` (pg): import, GC, directory fallback
  models/                  – ~137 game data model files: the source of the master table schema
                             (tools/schemagen reads them as a regex IDL; docs/schema.md)
  bin/
    run_ingest.rs          – Standalone CLI for master data ingestion (deprecated: master_ingest
                             with `ingest.source: local`)
    master_registry.rs     – Master data manager (registry), runs on the same config file
    master_ingest.rs       – Registry-driven ingest role (`ingest` config section; or
                             `ingest.source: local`: the master directories, no registry)
    egress_relay.rs        – Egress relay role (`egress_relay` config section)
    bench_profile.rs       – Per-stage latency benchmark for the profile proxy path
    bench_stages.rs        – Offline per-stage CPU / allocation profile of the proxy
                             path on a captured response body (no accounts needed)
tools/
  schemagen/               – Its own Cargo project (empty [workspace] table, own lock file,
                             not a workspace member; depends on crates/sekai-schema by path):
                             reads src/models/ and overrides.yaml (file stems, table-name and
                             collision decisions, unique keys, Cloud indexes) and writes
                             schema_info.json, ent_schemas/generated/*.go (Haruki-Cloud's Ent
                             schemas) and docs/migrations/master_tables.sql; `--check` only
                             compares (CI job `Schema drift`). See docs/schema.md
  nuverse_schema_generator/ – C# (Mono.Cecil) tool that reads Assembly-CSharp.dll from an
                             Il2Cpp DummyDll dump and writes a bundle set
                             (Data/structures/<game-version>/nuverse_schema_bundle.json +
                             manifest.json); every path is an argument; master-key collisions
                             are decided only by master_key_decisions.json; unresolved refs
                             are reported (--resolve-nested-refs fixes nested-type refs)
  test_nuverse_bundles.py  – Checks the committed bundle sets (manifest digests, versions) and
                             that master_key_decisions.json reproduces every committed
                             bundle's collision winners
docs/
  configuration.md         – Config loading, unknown keys, secret indirection, region roles,
                             startup checks and strict_config
  auth.md                  – Public API auth: simple JWT and Hydra, dispatch, open mode,
                             legacy derivation, startup errors, signing keys, rollout
  nuverse-schema-guide.md  – Nuverse schema assets: layout, field naming, update workflow
  metrics.md               – Every Prometheus metric, its labels, access and suggested alerts
  internal-protocol.md     – /internal conventions, endpoint→capability table, tokens and
                             their rollout order, the /version shapes, adding an endpoint
  master-fixtures.md       – Private real-payload fixtures for the master byte-equality harness:
                             layout, case.json, how to capture a case
  compact-catalog-exports.md – The compact JP / EN catalog files: encoding, reading rules,
                             when they are generated
  master-registry-storage-and-ingest.md – registry content in PostgreSQL (blob store) and the
                             registry-driven multi-target ingest design
  deprecations.md          – Deprecated features (in-sync ingest, run_ingest, registry file
                             state and fs blobs, API-node git push; removed in 8.0.0): why,
                             how to migrate, their release notes (English and Chinese)
  release-7.0.0.md         – The 7.0.0 release (Chinese + English): changes per area, every
                             intentional behaviour change, upgrade guide, the test build
                             v7.0.0-<sha> then 7.0.0, rollout order, validation, rollback,
                             known limitations
  schema.md                – The single schema source: generator, overrides, naming rules,
                             the DDL, ENGINE_VERSION / mapping hash, Haruki-Cloud coordination
  migrations/              – DDL for ingest targets that run with `create_tables: false`:
                             master_tables.sql (generated psql script, idempotent, every
                             table; `-v dry_run=on` prints the plan only) — apply before
                             shipping a schema_info.json that adds tables or columns;
                             the dated files are the hand-written history
Data/registry/             – Default `registry.state_dir` (runtime, git-ignored): registry
                             JSON state (per-region manifests); music_metas blobs
Data/structures/           – Committed Nuverse schema assets: bundle sets under <game-version>/
                             (nuverse_schema_bundle.json, *.avsc, manifest.json with gameVersion
                             and sha256), usable as a bundles directory; the root files are the
                             legacy 6.0.0 copies (no manifest; identified as 6.0.0 by digest)
src/testdata/config/       – Production-shaped configs (primary, standby, registry, ingest,
                             relay; placeholder values) that must validate with zero problems
src/testdata/wire/         – Exact wire bytes of every /internal DTO and notice, and the AppError
                             kind table (kind, message, HTTP status, failover class)
tests/ingest_memory.rs     – Peak-heap integration test of a registry ingest (PostgreSQL-gated)
tests/module_boundaries.rs – Workspace boundaries on the parsed sources (syn: use trees,
                             paths, macro tokens, `super`/`self` resolved) and manifests:
                             src/registry and src/ingest name no crate::api / crate::client
                             item and of the updater only the syncer; the syncer's files use
                             only the client's version identity; no `is_cp_server`; crates/
                             depend on no workspace crate but sekai-core
tests/startup_auth.rs      – Runs the API binary per auth setup: an unusable scheme stops it
                             before any login; open mode, legacy simple JWT and Hydra (local
                             fake issuer) answer as configured
tests/startup_listeners.rs – Runs the API binary with an unusable internal_listen: it must
                             exit before any login (a counting fake game server sees nothing)
tests/startup_deprecations.rs – Runs run_ingest and master_registry: each deprecated feature is
                             warned about once with its migration link; SQLite state warns nothing
tools/generate_mysekai_followups.py – Generates MySekai follow-up models from an il2cpp
                             dump (see docs/mysekai-followups.md); tested by CI (Python tools)
schema_info.json           – DB schema used by the ingest (generated by tools/schemagen)
ent_schemas/generated/     – Haruki-Cloud's Ent schemas (generated by tools/schemagen)
haruki-sekai-configs.example.yaml – Configuration template
```

## Key Concepts

### Workspace (`crates/`)
The root package keeps its name, lib name and binary names; the crates hold code every role
shares. Rules:

- Dependencies point one way: the app depends on `sekai-core`, `sekai-crypto`, `sekai-http`
  and `sekai-internal`; those never depend on the app or on each other except through
  `sekai-core`. Keep them free of the game client, the HTTP routes and the database layer
- `src/registry/` and `src/ingest/` take shared types from `sekai-core`, never from
  `crate::api` or `crate::client` (`tests/module_boundaries.rs` enforces it). The registry's one
  indirect edge to the client is pinned there: it uses `updater::sync` (`MasterSyncer`,
  `build_syncers`, `BUNDLE_VERSION_ENTRY`), whose files use only the region's version identity
  (`VersionState`, `VersionEvent`, `VersionError`). A syncer takes no client: whether the region
  is served here is `VersionState::has_client`. Use
  `ServerRegion::ALL` wherever something must cover every region (registry GC, state import):
  a hand-written list that misses a region lets GC delete that region's blobs
- Moved items stay reachable at their old paths through `pub use` (external users build
  against the lib); fallible helpers keep their `AppError` signatures there as thin wrappers
- A crate's error type converts into the `AppError` variant the code produced before the move,
  with the same message, and its `Display` text equals that `AppError`'s text
  (`CoreError`, `sekai_crypto::Error`; tests in `src/error.rs`). Never let a move change an
  error kind, message or HTTP status
- Logging: `sekai_http::logging::init` gives every workspace crate (`WORKSPACE_TARGETS`)
  `backend.log_level` and other targets `warn`; a module moved into a crate keeps its console
  component name. Add a new crate to `WORKSPACE_TARGETS`
- `env!("CARGO_PKG_VERSION")` in a crate is that crate's version (0.0.0); anything that
  reports the app version (`haruki_sekai_build_info`, startup banners) stays in the app package
- A new crate goes into `members`/`default-members` in the root `Cargo.toml`, is copied by the
  Dockerfile (`COPY crates ./crates`, already covering `crates/`) and gets `publish = false`.
  `sekai-schema` spells out its package fields instead of inheriting them (tools/schemagen, a
  separate Cargo project, builds it) and logs nothing, so it is not in `WORKSPACE_TARGETS`

### Server Regions & Protocols (`client/protocol.rs`)
- **CP servers** (Jp, En): Use cookies, JWT credentials, `PUT` login, direct AES-encrypted responses
- **Nuverse servers** (Tw, Kr, Cn): Use access tokens, `POST` login, CDN-based master data, flat array responses that need restoration
- A region's family is a fact of the region (`ServerRegion::family()` → `ProtocolFamily`),
  never configured. What differs between the families is a method of the `Protocol` trait
  (`Cp`, `Nuverse`), reached with `protocol::for_region(region)` or `SekaiClient::protocol()`:
  the login request (`login_request`), the user id a login reports (`login_user_id`), whether a
  login carries its versions (`login_carries_versions`, `login_carries_version_metadata`), the
  login metadata endpoint (`metadata_path`), schema restoration (`uses_schema_bundle`,
  `restore_api`, `master_schema`), the master source and payloads (`master_source`,
  `master_payloads`), API path variants (`ranking_border_path`), image access (`mysekai_photo`,
  `housing_thumbnail`, `profile_card_thumbnail`, `music_score`), account file format
  (`parse_account`, `login_needs_user_id`), the account provider (`supports_account_provider`)
  and the version file's empty `assetHash` rule (`empty_asset_hash_is_valid`)
- Never branch on the family elsewhere: add a `Protocol` method instead (a test in
  `tests/module_boundaries.rs` rejects `is_cp_server(` anywhere in `src/`; the method stays on
  `ServerRegion` for library users). The protocol describes requests and decisions; sending
  stays with the client and `GameTransport`. `client::sekai_client::tests::protocol_wire` pins
  every request a CP and a Nuverse client send (method, path and query, headers, body digest):
  a failure there is a change to what the game servers see

### Data Flow (Game API Call)
1. `RegionRouter` picks a target in ascending priority order (local client at
   `local_priority`, remote upstreams from `upstreams`), skipping targets with
   an open circuit breaker
2. Local target: select account session (round-robin), serialize request body →
   MessagePack → AES-128-CBC encrypt, send HTTP with session token + headers
   through the region's active egress route (see "Egress Failover" and "Game Transport")
3. Remote target: forward via the peer's `POST /internal/sekai-api` (the peer
   executes on its local client only, so forwarding cannot loop)
4. Receive encrypted response → AES decrypt → MessagePack → JSON
5. Return ordered JSON to API caller

### Game Transport (`client/transport.rs`)
Every request to a region's game API host goes out through `GameTransport::send`: game API
calls (decoded and raw, CP master splits and `/internal/game-stream` included), logins and
standby/failback probes, the Nuverse login metadata, CP images and blobs. Rules:

- Never build a game-host request anywhere else (no `http_client` / route client
  `.get()`): headers, token rotation, route reporting and
  `haruki_sekai_game_http_requests_total` would be missed. CDN downloads, public
  thumbnails, cookies and the account provider are not game-host traffic and keep their
  own clients
- `send` applies the headers in one order: identity (from `VersionState`; `Exchange::Metadata`
  sends only `X-App-Version` / `X-App-Hash` and drops configured data/asset version headers),
  configured headers and the JP cookie (never a configured `x-request-id`, nor a configured
  `device_id` when a Provider device id is given), `device_id`, `X-Session-Token`, a fresh
  `X-Request-Id`. A login by credential (`Exchange::CredentialLogin`, a Provider login)
  carries no session token
- It stores the response's rotated session token for every exchange except a login by
  credential (the client reads its token from the response itself), and reports an HTTP answer to a
  game call or image on the active route (`note_route_alive`). Login verdicts
  (`note_login_success` / `note_failure`, standby probes) and a call that got no answer
  (`handle_route_failure`) stay with the client, which can log in through other routes
- Game calls and CP images go through `SekaiClient::send_api` (`Target::Api` / `Target::Image`):
  the account's api lock is held from before the token is read (`Sent`) until the response
  headers are in, so the token the response rotates is stored before the next call on the
  account reads it; a game-call GET is retried once on a network failure. Logins and metadata
  reads take an `ApiGuard` (the proof the caller holds the api lock) and read the session from it
- CP images are reachable without auth (the public image routes), so they must never crowd
  out game calls: `get_cp_image` takes the account's image slot (`AccountSession::lock_image`)
  before queueing for the api lock (at most one image in front of a game call per account), is
  tried once (no retry) and gets its headers within `IMAGE_HEADER_TIMEOUT` (10 s); the body is
  read after the lock is released. A game call waits behind at most one image, for at most
  that long
- The transport is a borrowed view built per call (`SekaiClient::transport`), so it always
  sees the client's current `egress` pool and `headers`

### Game-Call Recovery (`client/sekai_client/recovery.rs`)
Every game call that recovers goes through `RecoveryDriver<M>`: decoded calls
(`get_game_api`, `post_game_api_body`, mode `Decoded`) and raw GETs (`get_game_api_raw`: CP
master splits, `/internal/game-stream`; mode `Raw`). Rules:

- One status table, `classify_status(status, content_type)`, for every game response (decoded
  and raw calls, logins, the login metadata). 200/400/404/409 octet-stream are answers;
  403/426 octet-stream and XML-403 are recovered (relogin, version refresh + relogin, cookie
  refresh); 503 is `UnderMaintenance` whatever the type; a status the game never sends (a
  proxy's 502/504/429) is `InvalidHttpStatus`, a target fault, so routers fail over (the
  standby also covers primary IP bans); anything else is `Unknown` with the body. Never
  classify a game response anywhere else. The one exception is a Provider login (a login by
  credential), which checks its status first: 200 is the login, 426/503 keep their meaning,
  any other status is `InvalidHttpStatus` (`credential_login_status`, docs/failover.md,
  "Provider logins")
- The status decides the class before the body is read, on both paths: a body that cannot be
  read is a `NetworkError` only for an answer; a rejection keeps its class, and its body is
  read for the message only, within `REJECTION_BODY_WAIT` (10 s; a raw GET's header bound when
  shorter), else empty
- A mode decides only what it reads: `Decoded` reads an answer's body whole and a
  rejection's within the bound above (drained, so the connection stays reusable); `Raw` returns
  an answer unread and reads only a `FailWithBody` rejection's body
- Recoveries are the same on both paths: the `Sent` single-flight check, futility (one
  relogin per request and error kind), and the gate-aware 426 branch (a relogin refused with
  426 waits `UPGRADE_RETRY_WAIT` (10 s) and logs in once more, unless the login gate is
  closed: then it fails at once)
- A failed relogin (a recovery's, or the login before a session's first use) reports
  `UnderMaintenance` when the game is in maintenance (`relogin_failure`), and otherwise the
  class of the rejection it recovered from (`SessionError` / `UpgradeRequired`). Maintenance
  is not a target fault: routers return it instead of falling back to a node that would be
  in maintenance too. Never collapse it again, and never narrow the other relogin failures:
  they must keep triggering the standby fallback

### Credential Sources (`client/credentials.rs`)
A region client gets its accounts from one `CredentialSource`, chosen from its config by
`credentials::for_server`: `ProviderSource` (`account_provider: external`, never a
standby), `PushedSet` (`ServerConfig::is_standby`: `account_sync.receive` on local
accounts) or `LocalFiles`. Rules:

- The client never branches on the account kind (`session.provider()`,
  `account_sync.receive`): it asks its source. Loading and reloading (`load`: file sources
  read the directory, a Provider re-reads every session's credential in place), the
  storage setup (`prepare`), pushes (`import`, standby only; `export`), updates (`updates`:
  directory watcher or Provider polling), first use (`first_use`: a Provider logs in under
  the call's api lock), the login credential (`login_credential`: payload, device id and
  `LoginStyle`: `Session` for file accounts, `Credential` for a Provider, which sends no
  session token, accepts only a 200 and takes its token from the response; never inferred
  from the device id), the photo-read recovery (`recovers_photo_reads`: only a Provider's
  MySekai photo read goes through the recovery driver; file accounts read it with one call),
  the per-call check and device id (`decorate_call`), and login-failure classification
  (`classify_login_failure`: a Provider 403/500 is `LoginFailure::Credential`, re-read,
  retried once with a different fingerprint, deferred when it stays rejected)
- `logs_in_at_load` is false for `PushedSet` (a standby never logs in at load: the master
  is logged in with the same accounts) and for `ProviderSource` (logs in on first use)
- A reload keeps the session of every unchanged account (`AccountSession::loaded_from`, the
  account as loaded, whatever a login changed since), token included; new and changed
  accounts get new sessions, removed ones leave the pool. Only `LocalFiles` logs in at a
  reload: new sessions and kept ones without a usable login. A reload resets the login gate
  and futility verdict only when the set changed or a session has to log in. So the account
  watcher's reload right after a push (the standby's "double reload") changes nothing (the
  gate included), and an unrelated file edit does not log every account in again
- Account file formats, the pushed set's 0600 atomic write and the export order (files
  sorted by path) are unchanged; a new source implements the trait and is picked in
  `for_server`

### Version Identity (`client/version_state.rs`)
A region's version identity is the version file (`servers.<region>.version_path`), the state
last applied from it and the identity request headers (`X-App-Version`, `X-App-Hash`,
`X-Data-Version`, `X-Asset-Version`). One `VersionState` per region and node owns all three
(`AppState::version_states`; a served region's is its client's, a remote-account producer's
`RegionContext` shares the region's, a registry or peer-only region has a standalone one).
Nothing else writes the file or the identity headers. Rules:

- Every writer calls `VersionState::apply(VersionEvent)`: persist (under the region's version
  lock), apply (applied state + headers), notify (the headers' watch channel; a new applied
  app identity resets the attached client's login gate). Events and their writers:
  - `Pushed(AppIdentity)`: `POST /internal/app-identity`, the registry's `PUT /v1/app`
    (`MasterSyncer::store_app_identity`). Unconditional, a downgrade included; the only way
    an appVersion goes back. The file must exist
  - `OwnerAdopt { identity, source }`: a syncer taking its owner's identity while the master
    data is unchanged. Forward only (`version_file::adopt_decision`)
  - `LoginSupplied(DataVersions)`: a login / the Nuverse login metadata (426 recoveries, the
    producer's version check, the provider path). Headers only: never the file, the applied
    state or the app identity (a game server's appVersion is never adopted)
  - `FileReread(VersionInfo)` (`reread()`, `SekaiClient::refresh_version`): 426 recoveries,
    and a file another process wrote (the standby's external version writer). The app
    identity follows the file; the data/asset headers only when the file's values differ
    from the ones last applied, and never to a version older than the header holds (a file a
    lagging process wrote; `header_follows`, the same for every event that applies the file).
    Only a login or the first load moves a data/asset header back
  - `Published(VersionInfo)`: the producer's and the syncer's new master version, merged into
    the file (on-disk app identity wins unless empty) with a `<dataVersion>.json` snapshot
  - `PublishedAdopting { version, identity, source }`: `Published` with a peer's identity (a
    syncer's owner, a remote-account producer's account node) adopted forward only in the same
    write and the same apply, so a new app identity (and its gate reset) never goes live with
    the old data/asset versions. Never adopt and publish as two events
- `apply` returns `Applied { file_changed, identity_changed, version }`; a failure is
  `VersionError::Persist` (nothing written) or `VersionError::Apply` (written, not read back:
  a caller with a client surfaces it, `/internal/app-identity` as "header refresh failed")
- The client sends the identity headers from the state; `SekaiClient::headers` holds only the
  configured headers and the JP cookie (a configured identity header moves into the state at
  construction and is replaced by the first apply). Read them with `identity_headers()` /
  `wire_header(name)`, the applied state with `version()`
- A state belongs to one client (`SekaiClient::with_version_state`; a second attach fails)
  and to one region: `RegionContext::new` refuses a state of another region, version file or
  patch pin (`VersionState::describes`). A `RegionContext` built without a client (the
  remote-account producer) attaches nothing. Code without an explicit state for a region
  (`AppState::version_state`, the scheduler's and `build_syncers`' fallbacks) takes
  `VersionState::shared`: one live instance per region and version file, never a new one per call.
  Never hold its lock outside `VersionState`
- File formats are unchanged; `VersionHelper` is a standalone reader kept for library users

### Egress Failover (`client/egress.rs`)
Accounts, sessions and keys live on one node; `servers.<region>.egress` lists the ways
out to the game server (direct, or an HTTP CONNECT proxy on another node), first =
primary. Only game API host traffic follows the active route; CDN downloads and public
thumbnails keep the node's default client. Rules to keep when touching this code:

- The verdict is a differential probe, never a status-code table (a blocked IP and a
  stale app identity both surface as 403/426/5xx). After consecutive route-level
  failures (failed logins, or game calls with no HTTP response) across accounts, the
  same account logs in through up to two standbys: success there switches the region;
  failure everywhere closes the **login gate** (logins fail fast, one probe per
  backoff, 30 s doubling to 5 min) and rests the standbys for 30 min
- A relogin that succeeds but is followed by the same rejection is futile: a request
  relogins at most once per error kind, and repeated futility closes the gate until a
  game call works. A new applied app identity (`VersionState`) and `reload_accounts` reset
  the gate, so a pushed app identity recovers at once
- After a 426 relogin, `adopt_login_versions` reads the new data/asset versions (Nuverse
  6.4+ logins carry none, so from the login metadata endpoint). Without it a data update
  loops: 426, relogin, 426. That loop (about five logins a second) is what got an egress
  IP refused on 2026-11-12
- Recoveries re-read the version file on every 426, and the file lags a data update by
  minutes. Applying the file (`VersionState`) therefore moves the data/asset headers only
  when the file's values changed since they were last applied (the applied state, which
  only an apply sets; `read_file` changes nothing). Never let a file re-read take back
  versions a login supplied
- A recovery gets the `Sent` snapshot of the failed call (token and data version, read
  under the api lock in `send_api`). If either has changed since, another request did the
  work and the call just retries. Only a relogin the request itself performed can count
  as futile
- Call failures (no HTTP response) and login failures are separate streaks. Any HTTP
  answer clears the call streak; a login that never reached the game (`NetworkError`)
  never closes the gate; on a single-route region call failures are not counted at all
- Version checks (the producer's every-minute check, `/internal/login-probe`) call
  `SekaiClient::probe_login`, never `login` (`login_locked` is private): it holds the api lock
  for the whole check and logs in through `probe_login_locked`. A failure is logged and counted
  (`haruki_sekai_version_probe_logins_total`) but never enters the failure streak, probes no
  standby and never closes the gate. The gate rations them like any login (`check_gate`): closed,
  it fails them fast; expired, the check is the half-open probe and re-arms it with a doubled
  backoff, so a rejecting route gets one check login per backoff even without serving traffic. A
  success is reported like any login (a login-caused gate reopens, a futility gate does not); a
  Provider account rejected with 403/500 after its re-read is deferred (`defer_provider_login`)
  as on a serving login
- A check login refused with 426 recovers inside `probe_login` (never re-implement it in a
  caller): re-read the version file, log in once more and adopt that login's data/asset versions
  (a CP login's own, a Nuverse one's from the login metadata read the check does anyway), so
  serving calls do not each hit the same 426. It counts no futility and never waits
  `UPGRADE_RETRY_WAIT`: a second 426 fails the check, and the next one comes within a minute. A
  Provider account's login before first use (`send_api`) recovers a 426 the same way
  (`adopt_login_versions_locked`)
- Lock order is `login_lock` then `api_lock` wherever both are held (`ensure_logged_in`, the
  recoveries, `handle_route_failure`, `egress_tick`, the metadata fetch inside a recovery). The
  types carry it: both are taken as `session.lock_login()` then `LoginGuard::lock_api()`, the
  api guard borrows the login guard (so it is released first), and every login or metadata read
  takes an `&ApiGuard` and reads its session from it. Never call `lock_login` while holding an
  `ApiGuard`. The Provider first-use login in `send_api` and the version check hold only the api
  lock. No parking_lot guard is held across an `.await`
- A switch invalidates every other session (`needs_login`); they log in through the
  new route before their next call. Tokens are never reused across routes
- `reload_accounts` drops an account only when another account logged in and its own
  error is not transient. When every login fails the accounts are kept: the cause is
  the route or the identity, and an empty pool would need a restart. Kept sessions that
  are logged in are not logged in again; when only the reload's own logins leave the
  decision open (a non-transient failure, no success), kept sessions log in one at a time
  until one succeeds, as the witness the rule needs. The witnesses stop when the gate is
  closed or one fails transiently (the open decision keeps every account). Whenever the
  route moved during the reload's logins (a witness's failure can complete the streak and
  switch), every failed login is retried on the new route before anything is judged
- Failback (`egress_failback: auto`) probes the primary with one login every 30 min,
  doubling to 6 h; `PUT /internal/egress {server, egress?, hold?}` switches or holds a
  route without a restart, `GET /internal/egress` reports every region
- A closed gate carries a `GateReason`: `Identity` only when a standby route's probe login
  was refused by the game with 426 (`Evaluation::note_refused_elsewhere`), `Route`
  otherwise (single route, standbys unreachable or resting, a 403 through another route,
  futility). A 403 is never identity evidence: the game refuses an egress IP with 403 too,
  and relays can share a ban a standby node's IP does not. It only moves from `Route` to
  `Identity` while the gate stays closed. `gate_reason()` is `None` once the gate refuses
  nothing; `GET /internal/egress` shows it as `gateReason` (`/health` does not).
  `gate_reason_for(error)` is what a relayed error's `x-haruki-gate` carries: the verdict
  only for a login-class error (`SessionError`, `UpgradeRequired`), the class the gate
  refuses with; any other error fails over at the peer as before
- Relogins are rationed by the region's `LoginBudget` (`servers.<region>.login_rate`, on by
  default: burst 2 × accounts (at least 10), 6 per minute; `per_minute: 0` turns it off with a
  startup warning and then never refuses, whatever `burst` says, which makes it the
  documented first-deploy switch in `docs/failover.md`; a negative or non-finite value fails config loading). `login_locked(api, LoginCause)`:
  `Relogin` (recoveries, logins before first use, the Provider first use) takes a token after
  the gate check and, with none left, fails with `SessionError` without sending or judging
  anything; `Load` (`login`: startup, reloads, witnesses) is never refused. Version checks
  (`probe_login_locked`) take no token: their every-minute schedule bounds them and serving
  relogins draining the bucket must not starve the producer. Standby and failback probes
  (`login_via`) are not rationed. Never add a login path that bypasses both the gate and the budget
- `/health` lists local regions (`sessions`, `egress`, `primary`, `gated`,
  `lastSuccessAt`) and reports `status: degraded` when one has no sessions or is gated.
  It also lists each region router's targets (`routers`: name, priority, kind, breaker,
  consecutiveFailures) and each master producer (`producers`: last check, result, error
  step and kind, failure streak, backoff); those parts are informational and never change
  `status`. Kuma
  matches the `degraded` keyword: only ever add fields to `/health`. While Redis or the master
  database, down at startup, has not answered yet, `/health` lists it under `dependencies`
  (`"connecting"`) and reports `degraded`; the key is absent otherwise

### Egress Relay and Standby Nodes
See `docs/failover.md` for the three roles and their config. Rules:

- The relay (`src/relay.rs`) is deliberately not a general proxy: CONNECT only, exact
  `host:port` allowlist (port 443 unless an entry names one), token as the Basic
  password, nothing logged about tunnel contents. TLS is end to end, so a relay holds
  no accounts, keys or tokens. Keep it that way: no plain-HTTP forwarding, no wildcards.
  The one non-CONNECT request it answers is `GET /metrics`: only
  `backend.internal_tokens.metrics` (`telemetry::relay_metrics_tokens`), never the legacy
  all-capability `internal_token` (the relay clears it) or the relay token; unset or
  unresolved (best effort: `secrets::reads` leaves it unread, so only a warning) it is 404
- A route URL can carry the relay token (`http://relay:<token>@host:9996`); never log a
  route URL, only its `name`
- Accounts move in one direction only: the master pushes its whole set to
  `account_sync.peers` (`POST /internal/accounts`). There is no endpoint that returns
  credentials, so a leaked internal token cannot be used to read accounts. Never log
  account JSON
- A standby (`account_sync.receive`, `PushedSet`) loads only
  `<account_dir>/synced-accounts.json` (owner-only, written atomically), ignores other
  account files, and does not log in at load: the same account logged in on two nodes
  displaces the other's session. A reload keeps the sessions of unchanged accounts with
  their logins. Its
  sessions log in on first use, which happens only when its router cannot hand the call
  to the master (`upstreams` entry with a priority below `local_priority`)
- An empty pushed set and a set with an invalid account are refused whole. The one
  exception is `clear: true`, which the master sends only when its account directory
  exists and holds no account file at all; the standby then drops its stored set. A
  missing directory or unusable files never clear a standby
- The standby loads a pushed set before acknowledging it (`import_accounts` reloads); do
  not rely on the account watcher for that. Pushes use a client that refuses redirects
- Role guard (`api::internal::standby_refusal`): for a region with `account_sync.receive`
  the node refuses peers' `sekai-api`, `sekai-image`, `login-probe` and `game-stream`
  with a `no_client` envelope (a target fault for every caller version, so a misrouted
  peer moves on; nothing logs in). Pushes, app identity, master reads and
  `GET`/`PUT /internal/egress` stay allowed (the switch is operator control, logs nothing
  in, and the standby may need it while it serves through a primary IP ban).
  `is_standby` is false on an external `account_provider` (receive has no effect there). The standby's own fallback is its router's
  `TargetKind::Local`, which calls the client directly and never passes the guard; keep it
  that way. A relayed call's error envelope (`sekai-api`, `sekai-image`) carries the
  answering node's gate verdict in `x-haruki-gate` (`api::internal::relayed_error_response`);
  a router does not hand a target fault on when the verdict is `identity` (`upstream::Failure`,
  outcome `identity_gate`), so a standby stays out while the master is gated for a shared
  cause. `route`, no header, and an unreachable master fail over as before (the standby also
  covers master IP bans): never widen `identity` beyond refusals seen through another route. Check new `/internal` endpoints that log in or touch sessions against it.
  `Config::forwarding_to_standby` (a `Config::validate` problem at startup) reports a master
  whose `upstreams` or `master_remote_source` points at its own `account_sync.peers`
- A session records the egress epoch of its last login (`mark_logged_in(epoch)`);
  `needs_login_on` is true when that is not the current epoch, which covers a login that
  was still in flight when the region switched
- `/health` also lists an enabled region whose client failed to initialise (0 sessions)

### Public API Auth (`auth.rs`, `docs/auth.md`)
- Two `Authenticator`s, each switched on its own (`auth.simple_jwt`, `auth.hydra`):
  `SimpleJwtAuthenticator` (`x-haruki-sekai-token`) and `HydraAuthenticator` (`Authorization:
  Bearer`, JWT access tokens checked locally against the JWKS). `Auth::authorize` picks the
  scheme by header (simple first when both headers are sent); a token a scheme refuses is never
  tried against the other, and a header of a scheme that is off is ignored (`Missing token`)
- A config with both off is open mode, on purpose (never "fix" it to fail closed), but loud: a
  startup banner and `/health` `"auth":{"mode":"open"}`. Open mode is explicit only
  (`Auth::open()`, or `Auth::from_settings` on such a config): `Auth::default()` and
  `Auth::new(None, None)` refuse everything (401 `Missing token`), so a library `AppState` with a
  default `auth` is never open. `/health` `auth` is absent on a simple-JWT-only node
  (production): keep it that way, and never let it change `status`
- Legacy derivation: while `auth.simple_jwt.enabled` is absent, simple JWT is on exactly when
  `database.enabled` and the signing key are set (as before the section existed). An enabled
  scheme that cannot work is a startup error in `main` (`Config::auth_settings`), before any
  login, `strict_config` or not; only the derived case stays a `validate` warning
- Simple JWT keeps its messages, statuses, Redis key and 300 s TTL byte for byte (the
  `api::middleware` router tests pin them); `exp` is checked only when present and non-null. The
  users database stays fail-closed (unreachable at startup: no start; later: 500)
- Hydra: `iss` exact, `exp` required, `aud` required when `audience` is set, scopes from `scp`
  or `scope`. Never accept an OIDC ID token as an access token, whatever `audience` / `issuer`
  say: a non-empty `client_id` is required, `nonce` / `at_hash` / `c_hash` refuse, a header
  `typ` other than `JWT` / `at+jwt` refuses (the refusal quotes at most 32 chars of the
  unverified `typ`); `allowed_client_ids` (when set) is enforced (403). Opaque tokens only with
  `introspection.enabled` (a token whose header is not a JWT's): the answer must be `active`, an
  `access_token` (Hydra introspects refresh tokens as active), then the JWT's time/iss/aud rules
  and `check_access`; an endpoint failure is 503, never cached; a JWT is never introspected.
  Introspection is reachable by any caller: keep it bounded (`max_concurrent` calls, single
  flight per token, `token_prefix` refusing unasked, inactive answers cached apart so they never
  evict active ones; no clear-all), and its client uses no proxy and follows no redirect.
  `leeway_secs` is per scheme (default 60, at most 3600). JWKS: never drop working keys on a failed or empty fetch; unknown `kid` refetches
  at most once per `jwks_min_refresh_secs` (single flight), a window only those fetches use (the
  startup and scheduled fetches never consume it, or a rotated key is refused until it reopens;
  a token whose waited-for fetch failed does not fetch again, or the refusal takes two fetch
  timeouts); the disk cache is loaded before the
  first fetch and a failed startup fetch is never fatal. Only asymmetric algorithms
- `AppState::auth` is built in `main` (`Auth::from_settings`); `AppState::jwt_secret` is kept for
  library users only. Test `AppState`s ask for open mode explicitly (`Auth::open()`)

### Metrics (`telemetry.rs`, `docs/metrics.md`)
- `haruki-sekai-api`, `master_registry`, `master_ingest` and `egress_relay` call
  `telemetry::install` (over
  `sekai_http::telemetry::install`) once at
  startup and serve `GET /metrics`, gated like `/internal`: bearer
  `backend.internal_tokens.metrics` or `backend.internal_token` (registry/ingest with
  neither: `registry.token` / `ingest.webhook_token`; `telemetry::metrics_tokens`; the relay
  takes only the metrics token, `telemetry::relay_metrics_tokens`), 404 when no token, 401
  on a wrong one. Never add an unauthenticated metrics path. On the API it moves
  with `/internal/*` to `backend.internal_listen` when that is set
- Emit through the helpers in `telemetry.rs` (names live in `telemetry::names`) and add every
  new metric to `docs/metrics.md`. Labels are bounded sets only: region, config names (route,
  target, ingest target; router target labels are unique, `upstream::target_labels`: an
  unnamed or clashing upstream is `upstream<n>`, never its URL), error kinds, fixed kinds
  (`LockPurpose`, `LoginPurpose`, `auth_failure_reason`, ...). Never a user id, uid, token,
  URL, raw path or free-form message (`telemetry::endpoint_kind` maps game paths to a fixed
  set)
- An `_info` gauge is retired by setting its old series to 0; `/metrics` leaves zero-valued
  `_info` samples out (`sekai_http::telemetry::drop_retired_info_series`). Set info gauges
  from persisted state at startup, not only on the next change
- Every wait on an account lock goes through `telemetry::timed_lock` (api lock, login lock,
  image slot, with a `LockPurpose`); every login request through `send_login` with its
  `LoginPurpose`
- State that changes with time alone (gate backoff, breaker cooldown) is set at the
  transition and refreshed on every scrape (`api::routes::refresh_metrics`)
- Tests capture metrics with `telemetry::testing::capture()` (a thread-local recorder; works in
  current-thread `#[tokio::test]`, not across `spawn_blocking`)

### Multi-Node Topology
- `/internal/*` is the protocol in `crates/sekai-internal` (`docs/internal-protocol.md`).
  Every endpoint needs one capability (`paths::ENDPOINTS`: `game_relay`, `account_push`,
  `app_identity`, `master_read`, `master_notify`, `egress_admin`, `metrics`). A node accepts
  the capability's own token (`backend.internal_tokens.<capability>`, optional) and the legacy
  `backend.internal_token`, which grants every capability; with neither the endpoints answer
  an empty 404, a wrong bearer an empty 401. With `backend.internal_listen` set, `/internal/*`
  and `/metrics` are served only on that second listener (`create_internal_router`, same
  layers and checks) and the public one answers 404 for them; unset, one listener serves
  everything (`docs/internal-protocol.md` has the per-node URL changes and the gap-free
  rollout). `main` checks (`BackendConfig::listen_addrs`) and binds
  (`sekai_http::server::reserve`, bound but not listening) both addresses before
  `init_app_state`, so a bad address exits before any login; keep anything that can fail on
  config alone ahead of the login round. The registry and ingest ignore `internal_listen`
  with a warning (`internal_listen_ignored`). `api/routes.rs` builds the `/internal` routes
  from `paths::ENDPOINTS` (handler per entry in `internal_handler`), one group per
  capability behind its `RequireCapability` route layer: it runs before body extraction, and
  handlers never check tokens themselves. Comparisons are constant time
- Every node-to-node call goes through `sekai_internal::InternalClient` (never a hand-built
  URL): it sets the bearer (none for an empty token) and `x-haruki-internal-proto: 1`;
  receivers accept requests without that header. Callers map its `CallError` onto the
  `AppError` and wording they used before (`Remote` → the peer's kind via
  `From<RemoteError>`). A peer entry's `token` is the token of the one capability that entry
  is used for (no client-side fallback to the legacy token). Capabilities apply only to API
  nodes: a `master_sync.notify` / `registry.subscribers` entry pointing at a registry
  carries `registry.token`, at an ingest `ingest.webhook_token`. `InternalClient`'s `Debug`
  never prints the token
- `GET /internal/master/{server}/version` answers the bare version file on success (bytes
  unchanged) and the error envelope on failure; read it with `decode_master_version`. Byte
  endpoints (image, game stream, bundle) answer an envelope as `application/json`, which
  the client turns into an error, never into bytes (a bundle envelope is never unpacked)
- Game API failover: per-region `upstreams` list of remote Haruki nodes; a
  region with upstreams but `enabled: false` (no local accounts) is served
  remote-only
- Master sync: each region has one owner node running the master updater; peer
  nodes configured with `master_sync.source_url` pull the owner's master bundle
  (`MasterSyncer`), triggered by the owner's `/internal/master-updated` webhook
  with `poll_cron` as fallback. Unpacking skips files whose bytes are unchanged
  (their mtime stays, so git and digest caches stay valid); the `produced` set
  still lists every bundle file, so pruning is unaffected.
  `master_sync.compress_bundle: false` asks the owner for an uncompressed bundle
  (same host or network). A syncer on a node that also serves the region applies the
  merged version through the region's `VersionState` (`VersionEvent::Published`), exactly
  like the producer (both through the publish pipeline's version stage): the data/asset
  headers must follow a sync, not only the in-memory version
- Remote-account master production: a node with `master_remote_source.url` runs
  the region's master pipeline locally but borrows a peer's accounts for the
  login probe and (CP) the encrypted master-split fetch, relayed as untouched
  bytes via `/internal/game-stream`. It builds no `SekaiClient` for the region: the
  producer runs on a `RegionContext` (settings, cipher, schema, the default HTTP client
  for the Nuverse CDN, the region's shared `VersionState`) and the `RemoteMasterSource`
  as its `VersionSource`/`PayloadSource`; a local producer uses `LocalAccounts`
  (`probe_login`, then the splits on the same session through `SessionSplits`)
- App identity is not polled on a node: it arrives via `POST /internal/app-identity`
  (`src/api/internal.rs`; sekai-apphash, or the registry's `PUT /v1/app`), which writes
  unconditionally, reloads the login headers and, on a change, notifies the region's
  `master_sync.notify` peers. A game server's appVersion is never adopted: `LoginResponse`
  has no app fields and login metadata only moves the data/asset version headers
- Node-to-node adoption is forward-only (`master::adopt_decision`): a remote-account
  producer taking its account node's identity, or a syncer taking its owner's (from the
  bundle, and from the owner's version file even without new master data), adopts only a
  newer appVersion (`x.y.z[.w]`), the same appVersion with another appHash, or a value
  where the local one is empty; never an older one. An adoption reloads the login headers
- appVersion is stored and sent exactly as pushed (the package manifest's
  `versionName`, which the server accepts, patch releases included).
  `servers.<region>.pin_app_version_patch_to_zero` is an opt-in escape hatch,
  off by default for every region, that makes the region's appVersion
  `major.minor.0` everywhere it is stored or sent: the version file
  (`version_file::persist_app_identity`, `persist_version_file`), the login headers
  (`VersionState`'s apply), synced owner identities and the
  registry's `GET`/`PUT /v1/app/{region}`. All go through
  `helper::effective_app_version(pin, version)`; never zero a patch elsewhere

### Master Data Pipeline
1. `MasterUpdater` checks game server for new data version
2. Downloads and decrypts master data (CP: split API; Nuverse: CDN + structure file)
3. Saves JSON files directly into the region's `servers.<region>.master_dir`; a table whose
   bytes did not change is left untouched (mtime included), as the syncer's unpack does
4. Hands them to the publish pipeline (`updater/publish.rs`, `MasterPublisher`), which the
   syncer runs too after unpacking an owner's bundle. Stages, in this order: compact
   exports (syncer only, JP and EN) → prune → in-sync ingest (`IngestionEngine`, optional; maps JSON
   filenames → tables with `schema_info.json`) → version (forward-only peer identity
   adoption in the same write as the version: `VersionEvent::PublishedAdopting`) → git
   (optional) → notify (`master_sync.notify`, producer, new master data only)

- Publish rules: fix a stage once, in `publish.rs`, never in the producer or the syncer. The
  file stages run only when the run wrote files (`Publication::produced`, a complete dump or
  unpack), the version stage only with a version to publish. The first failing stage ends the
  run (its `PublishStage` names it in the logs, `/health` and metrics); ingest, git and notify
  never fail one: a failed ingest is retried at the same version on the next trigger, a git
  outcome is recorded (`GitPushState`). Git pushes after a published version; the syncer's
  git stage (`git_reconcile`, on for both) also pushes while a push is pending (none succeeded
  in this process: once after a start, then after a failure, at the same version) and, on the
  syncer, after an export change. After a failed push such a reconcile waits out a backoff
  (1 min doubling to 30 min, reset by a successful push); a new version or export change is
  pushed at once
- On an asset version change the updater calls every `asset_updater_servers` entry whose
  `regions` list is empty or contains the region, in the background
  (`master/asset_updater.rs`): the download and publish never wait for it (a busy updater
  used to hold a publish for up to ten minutes). Calls for the payload already running are
  not started again; a newer payload stops the older one's calls first.
  A 409 containing "is disabled" (node does not own the region) is not retried; other 409s
  mean a job is running and retry `ASSET_UPDATER_MAX_CONFLICT_RETRIES`x at 60 s.
  The payload carries `app_version`, the appVersion the check logged in with (the account
  node's for a remote login), so an updater 7.3.0+ adopts a new Nuverse app version for the
  job it starts (after its own CDN probe); older updaters ignore the field
- A version whose production fails (download, decode, save) is held back per region and version
  (`VersionBackoff` in `master/backoff.rs`: 1 min doubling to 30 min; the key is the login's
  data/asset version, asset hash and cdnVersion). The version check (login) still runs every
  tick; only the download/decode/save and the asset updater calls wait. Another version, or
  a check with nothing to produce, starts afresh. Held-back checks count as `backoff` runs
- Compact exports (`updater/compact.rs`, `docs/compact-catalog-exports.md`): the syncer writes
  `compactCards`, `compactGachas` and `compactCostume3ds` for JP and EN only, never for a Nuverse
  region, where `compact*` names belong to the game. They are published files that clients
  decode: keep them lossless and their bytes stable, and give a changed encoding a new file name
  (an export at least as new as its source is not rebuilt). An export is optional: whatever goes
  wrong, drop it and publish the original. The whole-table writer is bounded by `MAX_TABLE_BYTES`
- Every producer has a `ProducerStatus` (`MasterUpdater::status`), registered by the
  scheduler in `AppState::producers`: the last check's time and result, the last failure's
  step (`version_file`, `version_check`, `download` or a publish stage) and error kind (closed
  sets, never error text: `/health` is public), the failure streak, the backoff deadline and the
  last published data version. `/health` lists it under `producers` and it never changes
  `status`; the same facts are metrics (`docs/metrics.md`)
- Game maintenance is not a producer failure: a `VersionSource::check` that returns
  `AppError::UnderMaintenance` (the sources leave it unlogged) ends the check as
  `MasterRunResult::Maintenance` — no failure count, the streak neither grows nor resets, the
  last error and the per-version backoff are untouched — and the producer logs only the
  transitions into and out of it. A version-check login that gets it counts as `maintenance`
  in `haruki_sekai_version_probe_logins_total` (debug log, not a warning)
- Downloaded payloads are decoded table by table with rows streamed (`master_stream.rs`),
  so the producer's peak memory is bounded by one row rather than the whole payload.
  Keep new master consumers on that path — never `unpack_ordered` a whole master.
  Object-shaped Nuverse `compact*` tables are the exception: they are held whole as JSON,
  but decoded column by column (`read_whole_table`, no whole msgpack tree next to the JSON
  one), and the row table derived from one is written row by row from its columns
  (`compact_derived_rows`), never materialized next to it. One payload is decoded at a time
  across regions (`DECODE_GATE` in `master/download.rs`), so those peaks do not stack
- A master payload request to the game (CP split, Nuverse blob, the game-facing request of
  `/internal/game-stream`) is bounded by its headers (`MASTER_HEADER_TIMEOUT_SECS`) and by
  lack of progress (`MASTER_STALL_TIMEOUT_SECS`), with `MASTER_TOTAL_TIMEOUT_SECS` only as
  the hard cap. Do not put a short total timeout on it: a split is tens of megabytes and a
  retry starts over. The node receiving a relayed stream reads it through the bulk internal
  client, which has no total timeout and bounds silence on that hop with its own read timeout
- Ingestion streams row batches bounded by row count *and* size (`ROWS_PER_BATCH`,
  `BATCH_BYTES` in `ingest_engine.rs`: a few master files have ~1k rows of 25-50 KB each);
  `master_database.ingest_concurrency` / `ingest.parse_concurrency` bound its memory.
  `tests/ingest_memory.rs` asserts the peak heap of a large-file ingest (PostgreSQL-gated)
- After a complete dump (every split decoded) or a complete bundle unpack, `*.json` files the
  dump did not produce are deleted before ingest and git push (`updater/prune.rs`); a failed or
  partial run never prunes. The producer deletes only after two consecutive complete dumps of
  different versions miss a table (the pending set records the dump's version:
  `<dataVersion>/<cdnVersion>` for CP, `/<cdnVersion>` for a CDN (Nuverse) package, whose identity
  is its cdnVersion alone; a re-dump of the same version, such as an ingest retry or a save that failed, is not
  a second dump; a set without a version, written by an older release, counts as another
  version's); both sides honour `BUILTIN_PROTECTED_TABLES` + `prune_protect`, `prune_min_ratio` and
  `prune_max_files`. Keep the protect list in sync with consumers' required tables. Ingest leaves
  the DB rows of a pruned table in place

### Master Registry
- The `master_registry` binary is the authoritative master data source other projects
  consume: it pulls each region from its owner via `MasterSyncer`, owns git push and
  ingest, and publishes per-region manifests (`contentHash` + `gitCommit`). State lives
  in `Data/registry/` JSON files, or in the `registry_state` / `registry_publish_history`
  tables when `registry.state_dsn` is set (files imported once into empty tables, kept).
  Run exactly one registry per state database (import/publish are not multi-writer safe;
  current manifests, app identity and metas pointers are cached in memory and refreshed
  only by that instance's own writes). Tables are created `IF NOT EXISTS`; there is no
  migration path, so a column change needs hand-written DDL. Rolling back to files: stop
  the registry, delete `<state_dir>/manifests/*/current.json` (startup `publish_missing`
  skips regions that already have a current at the directory's versions, which would serve the
  pre-DB manifest), clear `state_dsn`, restart
- A publish that fails after its sync is retried: the region is marked pending
  (`Registry::publish_tracked`, also used by the manual `POST .../publish`, so a manual success
  clears it) and a refresh (poll, webhook, `refresh` endpoint) publishes it again once its backoff
  has run out (1 min doubling to 30 min, so a publish that always fails does not hash the
  directory every poll). The retry runs over a settled directory only: after a sync that
  completed or failed before unpacking (the owner unreachable), never after one that failed
  mid-unpack (`MasterSyncer::directory_settled`), and never while another sync holds the region
  (`MasterSyncer::try_pause`). A sync skipped while the retry holds the lock (a webhook) is run
  right after it (`take_skipped_sync`). `Registry::publish_due` additionally compares the version
  file's data/asset/cdn fields with `current`, which catches the same state after a restart
  (`publish_missing` runs it at startup; an empty directory there is not marked pending).
  The failed-refresh log says who retries: the poll, or only the next webhook without `poll_cron`
- Master file content is served from the master directories (`registry.blob_store: fs`,
  default) or from `registry_blobs` in the state database (`pg`, requires `state_dsn`):
  zstd blobs keyed by SHA-256, stored before the manifest that lists them commits (the
  publish transaction checks), served decompressed with the same bytes and headers
  (`Last-Modified` = first stored). `blob/` then also serves retained snapshots' files;
  `files/` and `bundle` follow `current`. Existing manifests are imported in the background
  at startup (disk, else `git cat-file` at the manifest's `gitCommit`), reads fall back to
  disk while a blob is missing or the database is slow/down (2 s budget per read, then a
  5 s circuit breaker), and GC removes blobs no current/retained snapshot lists after
  `blob_gc_grace_secs` (min 300; GC aborts if any snapshot is unreadable). The state pool is
  8 connections with `pg`, 4 otherwise. See `docs/master-registry-storage-and-ingest.md`
- It also maintains the music_metas feed (`metas.rs`, omakase rows injected), serves the
  app identity (`GET /v1/app/{region}`: the override, else the synced version file; `PUT`
  stores an override, writes it to the registry's own version file and pushes it to
  `registry.account_nodes`; an override older than the owner's keeps winning, with a
  warning, until `DELETE`), and fans `master-updated` notices out to
  `registry.subscribers` (body `{server, dataVersion, contentHash, gitCommit, changedFiles,
  removedFiles}`; the last four were added compatibly, receivers must still re-read `current`)
- `current` carries that effective app identity, and its ETag covers the app identity,
  versions and file set. An app-identity change republishes `current` with the same files
  and `gitCommit` (history line, subscriber notice) without waiting for new master data:
  PUT/DELETE at once, the owner's identity on the next refresh (its webhook, else the poll).
  Read the appVersion from `current` or `app`: a `manifests/{hash}` snapshot identifies a
  file set, and a CDN keeps the copy it first cached
- `/health` reports `status: degraded` when an enabled mirror has not been checked
  since startup or its last git push failed (`gitPending: true`). The first sync
  reconciles its existing git worktree even when the owner's version is unchanged;
  only a fresh remote check or successful push clears pending state
- CDN contract: pointers (`current`, `files/{name}`, `music_metas.json`, `app`) are
  `no-cache` + ETag; digest-addressed `blob/{sha256}` and `manifests/{hash}` are
  immutable — never serve changing bytes under a digest URL; their 404s/503s are `no-store`
- Compression: every registry response except the bundle (`application/x-tar`) is
  compressed per `Accept-Encoding` (gzip, zstd; `registry::encoding`), music_metas from
  `<sha256>.json.gz` / `.json.zst` written next to each blob (gzip 9, zstd 19; pruned with
  it) so the 2 MB feed costs no CPU per request. A coded body's strong ETag carries the
  coding (`"<tag>-gzip"`, the form Caddy's `encode` uses), `If-None-Match` matches any
  coding of the same content, and a 304 names the coding a 200 would have used. Handlers
  only see and emit base tags. `encoding::negotiate` mirrors tower-http's choice (a test
  compares them); bodies streamed through the layer must be fused streams

### Registry-Driven Ingest (`master_ingest`)
- Opt-in role: runs only as its own process with an `ingest` config section. The in-sync path
  (`master_database` on the syncer/registry/updater) is deprecated but unchanged (a startup
  warning); never point both at the same database
- Reads only its source (`ingest/source.rs`; a run talks to `ManifestSource` / `BlobSource`,
  never to a concrete source). `registry` (default): the registry's HTTP surface (`/health` must
  report `blobStore: pg`, then `current` and `blob/{sha256}`). `local`: for every region a target
  ingests, `servers.<region>.master_dir` / `version_path` of the same file, both required
  (`LocalSource`: the manifest is `build_master_manifest` of the directory, taken only while it is
  settled, i.e. no `*.json` newer than the version file, which the producer and the syncer write
  last, and the version file unchanged during the build; else `NotSettled` and the run's outcome is
  `waiting`, not degraded. A file removed or rewritten since the manifest is `Gone` and restarts
  the run; the reader verifies what it read); the single-node replacement of the in-sync ingest.
  The webhook (`POST /internal/master-updated`, bearer `ingest.webhook_token`) and the cron only trigger a reconcile of the source's current manifest.
  A registry source's `/health` body stays byte for byte (a test pins it); a local one adds
  `"source": "local"` with `"registry": null`
- Per target (`ingest.targets[]`, state keyed by target `name`): `master_ingest_state` (per-file
  sha256 + mapping hash, rows, missing_since), `master_ingest_version`, `master_raw` (only with
  `raw: true`, opt-in), `master_ingest_allow_shrink`. A file is rewritten when its sha256 or mapping
  hash (schema entry, DB columns/types, key, `raw`, `target::ENGINE_VERSION`, the table's
  `ingest_engine::table_transform_tag`) changed. `ENGINE_VERSION` is derived: the last entry of
  `ingest::engine_version::ENGINE_REVISIONS`, and a test pins the generic conversion
  (`ingest_engine::conversion_probe`) to it by SHA-256; when the probe moves, append a revision
  (rewrites every table of every region on every target: schedule it, docs/schema.md) or add the
  digest to the last revision's probes (no rewrite). Write-SQL changes are decided the same way
  by hand. Change a table's transform tag when only that table's transform changes (rewrites
  that table only)
- Per-table transforms (`json_to_sea_value_for_column`, both ingest paths): `cards.assetbundle_name`
  prefers a `res<n>_no<n>` `archiveDisplayType`; `cards.card_parameters` CP rows (JP/EN) are stored
  in the Nuverse shape `{"param1": [power by level], ...}` when every type's levels are exactly
  1..n, otherwise unchanged; `master_raw` stays the file's rows
- Each file is staged into a temp table, then upserted `ON CONFLICT (key) … WHERE … IS DISTINCT FROM`
  and stale keys deleted (keyless tables / no matching valid unique index: delete + insert; an
  index still being built concurrently is not valid). Steady runs
  commit a region in one transaction per target; runs above `stage_tables`/`stage_bytes` commit
  per file (status `staging`). Checks: min_ratio (override: allow-shrink), required tables, never
  backwards; removed files are cleared after two consecutive missing versions, never protected ones
- DB tests: `HARUKI_TEST_INGEST_DSN` (a user that may CREATE DATABASE), optional
  `HARUKI_TEST_INGEST_MASTER_DIR` for a full-directory equivalence run; the generated-DDL test
  runs `psql` (`HARUKI_TEST_PSQL` overrides the command)

### Deprecations (`config/deprecations.rs`, `docs/deprecations.md`)
Paths no production node uses are deprecated for one major version, then removed; never delete
one before that (external users run the binaries with these settings). The current ones are
deprecated since 7.0.0 and removed in 8.0.0. Deprecated now: the
in-sync ingest (`master_database.enabled`, API and registry), `run_ingest`, registry file state
(`state_dsn` empty) and the fs blob store, git push on an API node whose region runs a master
producer or the syncer.
Rules:

- A deprecated feature keeps working unchanged. Its binary logs it once at startup
  (`Deprecated: <setting>: ... migration: <docs/deprecations.md link>`); it is never a
  `ConfigProblem`, so `strict_config` does not refuse it
- To deprecate something: add a `Deprecated` variant (setting, message, anchor), report it from
  `Config::deprecations` for the binaries that run it, add its section to `docs/deprecations.md`
  (a test checks every anchor is a heading) and to the release-notes draft there. The production
  configs in `src/testdata/config/` must report none
- The replacement must exist first: `master_ingest` (`ingest.source: local` for a node without a
  registry), a SQLite or PostgreSQL `state_dsn` with `blob_store: pg`, `master_registry`'s git push

### Schema System
- Nuverse schema bundles (`client/schema_bundles.rs`, `docs/nuverse-schema-guide.md`):
  `nuverse_schema_bundle_path` naming a file keeps that bundle for the process; its version is
  the `gameVersion` of a manifest naming its sha256 (next to it, else a set in its directory or
  in the relative `Data/structures`, so the default root copy is 6.0.0 and a renamed copy is
  its source set), else unknown. Naming a directory, or `nuverse_schema_bundles_dir` (wins),
  chooses a set by the major.minor of the region's data version (never the app version: TW
  numbers its app 4.2.x; the newest set while the data version is unknown): the exact
  major.minor, else the newest older one; the region's own `sourceRegion`, then the highest
  `gameVersion`, then the last directory name break ties; a set that fails to load is passed
  over for the next (all failing: the region does not start). The region's selection and the
  staleness verdict follow the data version it sends now (`X-Data-Version`, a login moves it
  first); a response is restored with the set for the data version its request was sent with
  (`Sent::data_version` -> `RegionContext::schema_for_api`: the set a switch replaced, else
  one loaded for it, never moving the selection); a master decode loads the set for the
  version being produced without touching them (`schema_for_master`). A version of another
  major.minor rescans the directory (concurrent requests wait for that scan); a failed or
  second-best choice (an unknown version's too) is retried after 60 s, and is not reused for a
  master decode once that retry is due. A verdict reads the selection and the live version
  under its own lock. A bundle older (major.minor) than the data is a warning and
  `haruki_sekai_nuverse_schema_stale`, never an error. Unresolved refs are logged once per
  loaded file. `config/validate.rs` reports a bundles directory set on JP/EN (ignored) or
  unusable (unreadable, no set) on a region that loads it
- Changing a committed bundle changes master output bytes (field names and order) of every
  region that loads it: regenerate into a new `<game-version>/` set, never in place
- Single schema source (`docs/schema.md`): `src/models` + `tools/schemagen/overrides.yaml` ->
  `tools/schemagen` -> `schema_info.json` (table names, column types, unique keys), the Ent
  schemas Haruki-Cloud copies (`ent_schemas/generated/`, byte-identical to what ent_generator
  wrote, header included) and `docs/migrations/master_tables.sql`. Never edit a generated file;
  CI regenerates and fails on a diff
- Table names are lowercased type aliases pluralized by `sekai_schema::naming::pluralize`
  (e.g., `MusicArtist` → `musicartists`); the ingest resolves master file stems with the same
  module (`resolve_stem`), so the two cannot drift. Every table's real file stem is listed in
  `overrides.yaml` (`file_stems`) and checked against that resolver
- Column `id` in JSON is mapped to `game_id` in DB (avoids PK collision)
- Every table has a `server_region` column for multi-region data

## Coding Standards

### Compatibility
- Guaranteed across a major version: the HTTP contracts (public `/api`, `/image`, `/health`
  incl. `degraded`, error bodies, `x-haruki-sekai-token` semantics, `/internal` envelopes,
  registry `/v1`), master output bytes, DB names, and config (existing YAML keeps parsing with
  the same meaning; new keys are optional). An intentional change to any of them is listed in
  the commit body and the release document (`docs/release-7.0.0.md` for 7.0.0)
- Not guaranteed: the Rust library API of `haruki_sekai_api` and the `crates/` (since 7.0.0).
  Change or remove public items as the design needs; no `#[deprecated]` shims. Deprecations
  are for features and settings (see "Deprecations")

### Language & Framework
- Rust 2021 edition, async with Tokio
- Every binary sets `mimalloc` as its global allocator (musl's malloc doubles the
  cost of the allocation-heavy msgpack -> JSON decode); keep it when adding a `bin`.
  The image sets `MIMALLOC_ARENA_EAGER_COMMIT=0` (idle RSS +2 MB instead of +12 MB)
- Axum for HTTP, SeaORM for database, tracing for logging
- Every PostgreSQL pool goes through `db::bounded_statement_cache` (one prepared statement per
  connection, `db::STATEMENT_CACHE_CAPACITY`; never 0, which leaks named statements). sqlx's
  default of 100 grew an ingest backend to 520 MB. `db::tests` checks each pool `db` opens
  (PostgreSQL-gated)
- Serve through `sekai_http::server::serve` (`serve_all` for several listeners), never `axum::serve`: it enables TCP keepalive on accepted
  sockets and an HTTP/1 header-read timeout (also the idle timeout between requests), so
  half-open connections cannot pile up until the process runs out of file descriptors.
  Never add a total-request timeout: the registry and the API stream long responses.
  Every listening binary (API, registry, ingest, relay) passes `sekai_http::server::shutdown_signal()`:
  `docker stop` sends SIGTERM, and a binary that only waits for Ctrl-C is SIGKILLed 10 s later
- sonic-rs for fast JSON, serde_json when key order matters

### Error Handling
- Define errors as `AppError` variants in `src/error.rs`; a workspace crate has its own error
  type that maps onto `AppError` (see "Workspace")
- Implement `From<ExternalError>` for automatic `?` conversion
- `AppError` implements `IntoResponse` with JSON error body: `{"result":"failed","status":N,"message":"..."}`
- Use `anyhow::Result` only in `main()` and CLI binaries, not in library code

### Naming & Style
- Modules/files: `snake_case` (e.g., `sekai_client.rs`)
- Structs/enums: `PascalCase`
- Functions: `snake_case`
- Game data models: all fields `Option<T>`, `#[serde(rename_all = "camelCase")]`
- Enum variants for game types: `#[serde(rename_all = "snake_case")]`
- Config enums: `#[serde(rename_all = "lowercase")]`
- Comments: only when clarifying non-obvious logic; do not over-comment

### Concurrency
- `Arc<RwLock<>>` (parking_lot) for shared mutable state
- `tokio::sync::Mutex` for async critical sections
- `AtomicBool` / `AtomicUsize` for lock-free flags and counters
- Parallel initialization via `tokio::spawn` + `futures::future::join_all`

### Logging
- Use `tracing::{info, warn, error, debug}` — never `println!` in library code
- The console formatter prints the fields of enclosing spans after the event's own (an
  event's `region`/`user_id` wins over a span's); a line outside any span is unchanged
  (`sekai_http::logging::tests` pins its bytes)
- Span fields are bounded, never player ids, URIs or query strings: the API's `request`
  span (`api::routes::request_span`) records `path` = the matched route template
  (`MatchedPath`, `<unmatched>` for a 404); the game-call spans record `region` and
  `endpoint` (`telemetry::endpoint_kind`), never the game path (`docs/metrics.md`,
  "Log context")
- Region-specific messages: prefix with `"{} message", region.as_str().to_uppercase()`
- Log levels: `error` for unrecoverable failures, `warn` for handled failures, `info` for state changes, `debug` for diagnostics

## Testing

- Most tests live in `#[cfg(test)] mod tests` blocks within source files; the ingest role's
  tests are in `src/ingest/tests.rs` and `tests/ingest_memory.rs` is an integration test.
  Each crate under `crates/` carries its own tests (`cargo test -p sekai-http`); a plain
  `cargo test` at the root runs every member
- Async tests use `#[tokio::test]`
- Tests requiring external services (DB, Redis, game servers) are marked `#[ignore]`.
  PostgreSQL ones read `HARUKI_TEST_INGEST_DSN` / `HARUKI_TEST_REGISTRY_DSN`
  (`HARUKI_TEST_INGEST_MASTER_DIR` optional). A bare `--ignored` also runs
  `updater::master_stream::tests::peak_memory_probe` (~500 MB msgpack) and
  `ingest_engine::test_direct_ingestion` (hard-coded local DSN), so CI filters to
  `--ignored --test-threads=1 ingest::tests postgres`
- A PostgreSQL test outside `src/ingest/tests.rs` must have `postgres` in its name, or CI's
  filter never runs it
- `src/testdata/wire/` is the node-to-node protocol (DTOs in `crates/sekai-internal`, re-exported
  at their old `crate::upstream` / `crate::api::internal` paths): a failing `api::wire_tests` or
  `upstream::tests::app_error_kinds_match_the_wire_table` means a wire change. Make it additive
  (new optional fields) and update the fixture on purpose; never edit a fixture to make an
  unintended change pass
- `client::sekai_client::tests::protocol_wire` is the game-facing equivalent: the golden
  request transcripts of a CP and a Nuverse client. Update them only for an intended change to
  what the game servers see, and say so in the commit
- Router-level behaviour (auth, `/internal` gating) is tested through
  `create_router(state).oneshot(...)`; `test_support` has a fake Redis, a fake peer node and a
  bare `AppState` (open mode, explicitly)
- Master decoder changes: run the byte-equality harness on the private fixtures
  (`docs/master-fixtures.md`) before shipping
- Return type: `anyhow::Result<()>` for tests with fallible operations

## Building

```bash
# Development build
cargo build

# Release build (thin LTO, codegen-units = 1, panic = abort, stripped)
cargo build --release

# Run server
cargo run

# Run master data ingestion (deprecated: master_ingest with `ingest.source: local`)
cargo run --bin run_ingest

# Run the master data manager (registry) on the same config file
cargo run --bin master_registry

# Run the registry-driven ingest role (needs an `ingest` section)
cargo run --bin master_ingest

# Run the egress relay role (needs an `egress_relay` section)
cargo run --bin egress_relay

# Real HTTPS through a local relay with the egress client (needs outbound network)
cargo test --lib relay -- --ignored

# Tests, a single test, and the PostgreSQL-gated ones as CI runs them
cargo test
cargo test <test_name>
HARUKI_TEST_INGEST_DSN=... HARUKI_TEST_REGISTRY_DSN=... \
  cargo test --lib -- --ignored --test-threads=1 ingest::tests postgres
HARUKI_TEST_INGEST_DSN=... cargo test --test ingest_memory -- --ignored

# One workspace crate only
cargo test -p sekai-core

# Lint and format (every workspace member)
cargo clippy --workspace --all-targets
cargo fmt --all

# Per-stage CPU / allocation profile of the game-API proxy path on a captured
# response body (JSON fixture): AES decrypt, msgpack decode, Nuverse restore,
# serialization, cache entry, gzip/zstd, the auth JWT, and the compression layer
STAGES_FIXTURE=ranking.json STAGES_PATH='/user/{userId}/event/1/ranking' \
  STAGES_BUNDLE=Data/structures/nuverse_schema_bundle.json cargo run --release --bin bench_stages

# Regenerate schema_info.json, the Ent schemas and the master DDL (docs/schema.md);
# --check only compares
cargo run --manifest-path tools/schemagen/Cargo.toml

# Docker build
docker build --build-arg VERSION=v1.0.0 -t haruki-sekai-api .
```

The Dockerfile is a cargo-chef multi-stage build (`rust:1.99-alpine` → `alpine:3.24`). The
image contains `haruki-sekai-api` (the default command), `master_registry`, `master_ingest`,
`egress_relay`, `run_ingest`, `schema_info.json` and `Data/structures`, and exposes 9999 (API,
`backend.port`), 9998 (`registry.port`) and 9997 (`ingest.listen`, which defaults to
`127.0.0.1:9997`). `git` is installed because `GitHelper` shells out to it. The build context and
both build stages copy `Cargo.toml`, `Cargo.lock`, `src/` and `crates/` (`.dockerignore` lists them).

The runtime stage pins exact Alpine package versions (`ca-certificates`, `tzdata`, `git`, `gnupg`,
`openssh-keygen`). Alpine drops superseded package versions from its index, which happens to `tzdata` several
times a year. When that happens, an uncached build fails at `apk add`, even though CI can stay green while the
layer comes from the registry cache. When the base image or a package moves, refresh the pins to the versions in
the current `v3.24` index.

## Common Tasks for Agents

### Adding a New Game Data Model
1. Create `src/models/{name}.rs` with `pub type X = Vec<XElement>;` and the struct definition
2. Add `pub mod {name};` to `src/models.rs`
3. Add the master file stem to `file_stems` in `tools/schemagen/overrides.yaml` (and
   `tables.<table>.unique_keys` / `indexes` when the default key does not hold for the real
   data of all five regions). The stem must be in `src/testdata/master_file_stems.json`
   (`files`: stem -> regions); add a stem new to the game there, with its regions
4. Run `cargo run --manifest-path tools/schemagen/Cargo.toml` and commit the model, the
   overrides, the stem list and every generated file (`schema_info.json`,
   `ent_schemas/generated/`, `docs/migrations/master_tables.sql`) together. Every file in
   `src/models/` must define a table: one the generator cannot read fails it
5. Rollout (docs/schema.md): apply `master_tables.sql` with psql to `create_tables: false` targets
   (`-v dry_run=on` first: a new unique index on a table with rows rewrites that table once),
   update Haruki-Cloud's copy of the Ent schemas, then deploy `master_ingest`

### Adding a New API Endpoint
1. Add handler function in `src/api/apis.rs`
2. Register route in `src/api/routes.rs` (protected routes go under the auth middleware layer)
3. If the endpoint proxies game API calls, use `proxy_game_api()` or model after existing handlers
4. A read whose answer does not depend on the calling account can go through
   `proxy_game_api_cached()` with a `CachePolicy` (window from `cache_ttls`, per region). Take
   `Query<CacheQuery>` so `?cache=false` skips the cache read for that request (the default
   uses the cache); only user-independent data may share an entry

5. The public image routes (housing and profile-card thumbnails, custom music score) take no
   caller auth on purpose (consumers fetch them without a token; paths are content hashes) but
   CP ones use a bot session, so they go through `RegionRouter::get_public_image`: concurrent
   requests for one image share a fetch (a cancelled caller hands the fetch to those still
   waiting), and a success is kept in memory for 60 s (8 MiB per region router, 2 MiB per image)
   only when the whole path is content hashes (`ImageKind::content_addressed`: the music score).
   Thumbnails are keyed by an object id that may survive an edit, so they are never kept. Never
   add per-user data to that cache; the mysekai route stays authenticated and uncached
   A CP fetch shares the bot account with game calls; see "Game Transport" for how images are
   kept from holding them up (one image slot per account, one attempt, 10 s header bound)

### Adding a New Error Variant
1. Add variant to `AppError` enum in `src/error.rs`
2. Add `#[error("...")]` message
3. Add HTTP status mapping in `status_code()` method
4. Add `From` implementation if converting from an external error type

### Modifying the Ingest Engine
- Table-to-file mapping: `resolve_table_name()` normalizes filenames (lowercase, strip underscores, try plural forms)
- Column mapping: JSON keys are normalized (lowercase + strip underscores), `id` → `game_id`
- Unmapped JSON keys are dropped (only keys matching a schema column are inserted)
- In-sync path: one transaction per file, DELETE existing region data, then batch INSERT
- Registry-driven path (`src/ingest/`): see "Registry-Driven Ingest" above; unmapped keys are
  counted in `master_ingest_version.unknown_keys` and kept in `master_raw` when `raw: true`

### Modifying Config
The config file path comes from the `CONFIG_PATH` env var (default
`haruki-sekai-configs.yaml` in the working directory; the file is git-ignored, copy
`haruki-sekai-configs.example.yaml`). Per-region server entries hold AES keys (hex),
account directories, master data paths and cron schedules. Two separate databases are
configured: `database` (users; `sekai_users` / `sekai_user_servers` are created with
`create_table_from_entity().if_not_exists()`) and `master_database` (master data tables
from `schema_info.json`). At startup (`db::connect_dependencies`) Redis and the master database
may be down: Redis starts as an empty `RedisSlot` (caches skipped, as if disabled) filled by a
background reconnect, the master pool connects lazily with a background ping
(`PendingConnection`). The users database must stay fail-closed: with `database.enabled` an
unreachable one stops the server (simple JWT without its database would be open mode). The
`auth` section (`docs/auth.md`) switches simple JWT and Hydra; without it simple JWT is derived
from `database.enabled` and the signing key. `apphash_sources` and `servers.<region>.enable_app_hash_updater` /
`app_hash_updater_cron` are deprecated and ignored (a startup warning names them).

Loading and checks (`src/config/`, `docs/configuration.md`):

- Every binary loads with `Config::load_file(Program)` and calls
  `ConfigFile::startup_check(Program)` right after logging starts (the API before it binds or
  logs in). Keys no setting reads are warned about with their path, never refused. A secret
  indirection that cannot be resolved stops only a binary that reads the setting
  (`secrets::reads`, conservative: when unsure, "reads"); the others leave it unset and warn
  (`ConfigFile::unresolved_secrets`), so one shared file keeps working when a secret is mounted
  into one container only. `Config::load()` (every secret resolved, unknown keys dropped) stays
  for tools
- The typed parse goes straight from the YAML text (`serde_ignored` over
  `serde_yaml::Deserializer`). Never round-trip the config through `serde_yaml::Value`: an
  unquoted all-digit AES key would come back as a float, errors would lose their location, and
  `Value` refuses repeated keys the typed parse accepts (a file that starts today must keep
  starting). The indirection pass reads the file a second time only when it has an `X_env` /
  `X_file` key, as `secrets::Raw` (keeps repeated keys, last wins)
- serde_ignored cannot see into an internally tagged enum (`account_provider`): such a block
  collects its own unknown keys (`ExternalAccountProviderConfig::unknown_keys`, a flattened
  `secrets::Raw`) and `load.rs` adds them
- A secret setting (token, password, key, DSN, URL with credentials) goes into
  `secrets::visit` so it accepts `X_env` / `X_file`; `every_secret_field_is_covered` and the
  table in `docs/configuration.md` list them
- A setting that can contradict another, be unusable or be silently ignored gets a check in
  `config/validate.rs` for the binaries that read it (`Program`), with its dotted path and a test.
  Checks only report: by default the binary starts as before, `strict_config: true` refuses.
  The example config and every file in `src/testdata/config/` must keep validating with zero
  problems and zero unknown keys (update a fixture only when production changes); the example's
  one exception is the API's report of its empty JWT signing key (inline, so the template starts
  with no variable exported)
- Region roles are derived (`ServerConfig::inferred_serve` / `inferred_master`) from the same
  conditions `main` and the scheduler act on; keep them in step when either changes. A declared
  `serve` / `master` is checked against them and changes nothing yet

Adding a setting:

1. Add field to relevant struct in `src/config.rs` with `#[serde(default = "...")]`
2. Add default function if needed
3. Update `haruki-sekai-configs.example.yaml`
4. Secret: add it to `secrets::visit`; cross-field rules: add a check to `validate.rs`

## Git commits

All commit subjects must follow:

```text
[Type] Short description starting with capital letter
```

Allowed types:

| Type         | Usage                                    |
|--------------|------------------------------------------|
| `[Feat]`     | New feature or capability                |
| `[Fix]`      | Bug fix                                  |
| `[Refactor]` | Restructuring without a behaviour change |
| `[Test]`     | Tests only                               |
| `[Chore]`    | Maintenance, dependency or build changes |
| `[Docs]`     | Documentation-only changes               |

Rules:

- Description starts with a capital letter.
- Use imperative mood: `Add ...`, not `Added ...`.
- No trailing period.
- Keep the subject at or below roughly 70 characters.
- **Agent attribution uses the standard Git `Co-authored-by:` trailer in the commit body, not a free-form `Agent:` line.** This makes GitHub render the co-author avatar on the commit page. The trailer must be on its own line, separated from the subject by a blank line, in the form `Co-authored-by: <Display Name> <email>`. Suggested values per agent:
  - Claude: `Co-authored-by: Claude Fable 5 <noreply@anthropic.com>` (substitute the actual model, e.g. `Claude Opus 4.7`, `Claude Sonnet 4.6`, `Claude Haiku 4.5`)
  - Codex: `Co-authored-by: Codex <noreply@openai.com>`
  - Copilot: `Co-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>`

Examples from this repo's history:

```text
[Feat] Add custom music score proxy routes
[Fix] Replace manual padding repeat
[Chore] Update dependencies
[Chore] Bump actions/download-artifact from 4 to 8
```

## GitHub Actions workflows

CI and releases reuse the shared workflows in
[seiunx-dev/ci-templates](https://github.com/seiunx-dev/ci-templates) (`@v1`). The files in
`.github/workflows` are thin callers; see `docs/ci-workflows.md` for the job-by-job layout.

- `ci.yml` (`CI`) runs on `main` pushes, pull requests targeting `main`, and manual dispatch: Rust lint (fmt + Clippy `-D warnings` for the crate and `tools/schemagen`), tests run once under cargo-llvm-cov with a Postgres service (plus the PG-gated `--ignored ingest::tests postgres` tests), an MSRV check against `rust-version` in `Cargo.toml` (1.94), Python tool tests, the schema drift check (`tools/schemagen` regenerates every generated schema file; any `git status` change fails), Sonar (scans the uploaded coverage, no second test run), Docker, and workflow lint (actionlint).
- `CI OK` is the only required status check; it fails when any CI job fails or is cancelled.
- Docker (inside `ci.yml`): PRs build only, and only when Docker inputs change. On `main` the image job does not wait for the tests: it runs in parallel and pushes the immutable `ghcr.io/team-haruki/haruki-sekai-api:sha-<full sha>` and `:sha-<7 chars>` as soon as the build finishes; the `Docker tags` job (template `docker-retag.yml`, after `CI OK`) then moves `:main` to that digest without rebuilding. `:main` therefore only follows commits whose `CI OK` passed and lags the `:sha-*` tags until then; deploy `:sha-<7 chars>` when the image is needed earlier.
- `release.yml` (`Release`) runs on `v*` tags and manual dispatch. A manual dispatch is a dry run: it builds the archives and publishes nothing.
- Test builds: a pre-release tag `v<Cargo version>-<first 7+ chars of the tagged commit>` (e.g. `v7.0.0-abc1234`) on a main commit whose `CI OK` passed publishes the same archives, re-tags that commit's `:sha-<sha>` image as `:<tag version>` only (no `:X.Y`, no `:latest`) and a GitHub pre-release that is never latest. The gate takes such a tag's version from the tag and the custom `Pre-release tag` job checks it against `Cargo.toml` (a tag equal to `v` + a Cargo version that carries its own pre-release, e.g. `-rc.1`, passes as before). Tag the formal `v<version>` on the same commit once the test build is verified: it promotes the same image ([docs/release-7.0.0.md](docs/release-7.0.0.md)).
- Release flow: bump `version` in `Cargo.toml` in a PR → merge → wait for `CI OK` on main → push tag `v<version>` → the gate checks tag == `v` + Cargo version and waits for `CI OK` on the tagged commit → linux-x64 / macos-arm64 / windows-x64 archives are built on the tag (asset names `haruki-sekai-api-<label>.tar.gz|zip`, plus `SHA256SUMS-<tag>.txt`; each holds the five role binaries the image ships, `schema_info.json` and `Data/structures`) → the main `:sha-<sha>` image is re-tagged as `:X.Y.Z`, `:X.Y`, `:latest` without a rebuild → the GitHub Release is published with auto-generated notes, which are then rewritten to the release notes standard (see [Release notes](#release-notes)). Never rewrite the version from the tag.
- Caches: Rust caches and the Docker registry cache (`:buildcache`) are written only from `main`; PRs and tags only read them. Release builds are cold builds on the tag.
- Concurrency: PR runs are grouped per PR and cancel older runs; every other event gets its own group per commit, so main runs are never cancelled.

Workflow maintenance rules:

- Reuse the shared templates first. Add a custom job or step only when a template genuinely cannot meet this project's needs; keep it in the thin caller (`ci.yml` / `release.yml`) with a comment explaining why the template was not enough.
- Fix template bugs and add missing template features upstream in `seiunx-dev/ci-templates` instead of working around them here; callers stay on `@v1`.
- Keep `permissions` minimal: `contents: read` by default, `packages: write` only on the Docker jobs, `contents: write` only on the GitHub Release job.
- Pin third-party actions in custom steps to a commit SHA with a version comment.
- Do not reintroduce `docker.yml`, `sonar.yml`, per-workflow prebuild/reuse logic, or main-push release builds.
- Do not add `needs:` on the test jobs to the Docker job, and do not suppress `githubactions:S7637` (full-SHA pins) in `sonar-project.properties`: the template's `sonar.yml` already ignores it for the `@v1` references.

## Release notes

Release notes follow the org standard in
[seiunx-dev/ci-templates `RELEASE_NOTES.md`](https://github.com/seiunx-dev/ci-templates/blob/main/RELEASE_NOTES.md) and are written in English.

- Title every release with the tag only, for example `v6.28.2`.
- Publish a tag as a pre-release only when it has an `-alpha`, `-beta` or `-rc` suffix, or is a test build `v<version>-<commit>`; every other tag is a regular release, and every tag gets a release.
- Omit empty sections, and end each item with its PR number `(#123)` (short commit SHA when there is no PR).
- After the `Release` workflow publishes a release with auto-generated notes, rewrite them to the standard (`gh release edit <tag> --notes-file <file>`).
- Never mention internal infrastructure (node or server names, private or tailnet IPs, internal hostnames, server paths) in release notes.
