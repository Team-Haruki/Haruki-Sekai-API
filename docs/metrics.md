# Prometheus metrics

`haruki-sekai-api`, `master_registry`, `master_ingest` and `egress_relay` serve Prometheus
metrics on `GET /metrics` of their listener (text format 0.0.4, `Cache-Control: no-store`). The
code is `src/telemetry.rs` (metric names and emit helpers) on top of
`crates/sekai-http/src/telemetry.rs` (recorder install and the gated route): every metric goes
through the `metrics` facade, and each of those binaries installs one Prometheus recorder at
startup. Other binaries (`run_ingest`, the benches) install none, so their metric calls are
no-ops.

## Access

`/metrics` is gated like `/internal/*`: `Authorization: Bearer <token>`, compared in
constant time. With no token configured the endpoint answers **404**, a wrong or missing
bearer **401**. There is no unauthenticated variant.

| Binary | Token |
|---|---|
| `haruki-sekai-api` | `backend.internal_tokens.metrics` or `backend.internal_token` |
| `master_registry` | `backend.internal_tokens.metrics` or `backend.internal_token`; with neither set, `registry.token` |
| `master_ingest` | `backend.internal_tokens.metrics` or `backend.internal_token`; with neither set, `ingest.webhook_token` |
| `egress_relay` | `backend.internal_tokens.metrics` only; without it 404. Never `backend.internal_token` (a relay does not hold the all-capability token) nor the relay token (it grants tunnels). Resolved best effort: an `_env`/`_file` indirection that does not resolve is a startup warning and leaves `/metrics` at 404, never a load error |

`egress_relay` answers `GET /metrics` on its tunnel listener (`egress_relay.listen`); every
other request there is still a `CONNECT` or refused.

On `haruki-sekai-api`, `/metrics` moves with `/internal/*` to the separate internal listener
when `backend.internal_listen` is set (the public listener then answers 404 for it): scrape
that address instead (`docs/internal-protocol.md`, "Separate internal listener").

`backend.internal_tokens.metrics` is the optional `metrics` capability token
(`docs/internal-protocol.md`): give Prometheus that token instead of the all-capability
internal token. A node that already has its internal (or admin/webhook) token gets
`/metrics` without any new key. Scrape it over the private network only, like `/internal`.

```yaml
scrape_configs:
  - job_name: haruki-sekai-api
    authorization:
      credentials_file: /etc/prometheus/haruki-internal-token
    static_configs:
      - targets: ["<node>:9999"]
```

## Labels

Only small, bounded label sets: `region` (`jp`, `en`, `tw`, `kr`, `cn`), names from the
config (egress `route`, router `target`, ingest `target`), error kinds (`AppError::kind()`),
and fixed sets listed below. Never a user id, uid, token, URL or free-form path.

Router `target` labels are unique within a region: the local target is always `local`; a
remote one carries its configured `name`, unless it has none, the name is `local` while the
router has a local target, or an earlier entry already uses it. Then it is `upstream<n>` (its 1-based position in
`upstreams`), or `upstream<n>_<k>` (smallest free `k` from 2) when a configured name already
is `upstream<n>`. Configured names are claimed before generated labels, so without such
clashes the labels are the configured names and `upstream<n>` as before. A renamed target is
logged at startup and `/health` lists it under the same label. Never a URL.

Info metrics (`*_info`, value 1) describe the present: when what they describe changes (a
data version, a schema bundle), the old series is set to 0 and left out of the `/metrics`
output, so only the current series is exported.

Gauges that describe state driven by timers (the egress gate, breaker cooldowns, session
counts) are refreshed on every scrape of the API server, so they are current even when no
event happened since.

## Metrics

### Process

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_build_info` | gauge | `binary`, `version` | Always 1 |

### Game client (`haruki-sekai-api`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_login_attempts_total` | counter | `region`, `purpose` | Login requests sent to the game, on any route, standby and failback probes and the master producer's check included: the login rate an egress IP shows (sum over `purpose`). `purpose`: `serving` (account loads, relogins, logins before first use), `version_check` (the producer's check, `/internal/login-probe`), `egress_probe` (standby probes of a failover evaluation, failback checks of the primary) |
| `haruki_sekai_login_success_total` | counter | `region`, `purpose` | Logins the game accepted |
| `haruki_sekai_login_failures_total` | counter | `region`, `purpose`, `reason` | Failed logins. `reason` is the error kind (`session_error` for a CP login refused with 403, `upgrade_required`, `network`, ...) or `http_<status>` for an unexpected 4xx/5xx |
| `haruki_sekai_login_gate_rejections_total` | counter | `region` | Logins refused locally because the login gate is closed (nothing was sent) |
| `haruki_sekai_login_throttled_total` | counter | `region`, `kind` | Logins the region's login budget (`servers.<region>.login_rate`) refused (nothing was sent): `relogin` (a recovery or a login before first use). Version checks are not rationed, so no other `kind` occurs today. Any steady rate here means something keeps needing new logins (two nodes displacing each other's sessions, a relogin loop) |
| `haruki_sekai_version_probe_logins_total` | counter | `region`, `result` | Version-check logins (the producer's every-minute check, `/internal/login-probe`): `ok`, `failed`, `maintenance` (the game answered that it is under maintenance; logged at debug level only), `gated` (gate closed, nothing sent). The login budget never refuses them: their schedule (one a minute per region) bounds them. Their failures never count against the egress route or close the gate, so they show here instead. A check login refused with 426 re-reads the version file and logs in once more: both logins count here, neither in `haruki_sekai_relogins_total` nor as a futile recovery |
| `haruki_sekai_relogins_total` | counter | `region`, `trigger` | Recoveries that went for a new login: `403` (session rejected), `426` (upgrade required; versions refreshed first), `xml403` (cookies expired; a cookie refresh), `provider` (a Provider credential re-read after a rejected login), `first_use` (a session that never had a usable token: a standby's account, a Provider account, a failed load), `egress_switch` (the region switched egress routes and the session's token belongs to the route it left). The gate may still refuse the login itself |
| `haruki_sekai_futile_recoveries_total` | counter | `region`, `kind` | A relogin succeeded but the game rejected the retried call with the same error (`kind`) |
| `haruki_sekai_sessions` | gauge | `region` | Account sessions in the pool (refreshed on scrape) |
| `haruki_sekai_egress_gate_closed` | gauge | `region` | 1 while the login gate refuses logins |
| `haruki_sekai_egress_gate_closures_total` | counter | `region`, `cause` | Gate closures: `login` (logins failed on every probed route) or `futile` (futile relogins) |
| `haruki_sekai_egress_active_route` | gauge | `region`, `route` | 1 for the active egress route, 0 for the others (`default` on a region without `egress`) |
| `haruki_sekai_egress_switches_total` | counter | `region`, `route` | Switches to `route` (failover, failback or operator) |
| `haruki_sekai_egress_probes_total` | counter | `region`, `route`, `kind`, `outcome` | Probe logins: `kind` `standby` (failover evaluation) or `failback` (primary check); `outcome` `success` / `failure` |
| `haruki_sekai_api_lock_wait_seconds` | histogram | `region`, `purpose` | Time a caller waited for an account's api lock (every taker: game calls, images, logins, recoveries, probes, credential swaps) |
| `haruki_sekai_api_lock_waiters` | gauge | `region`, `purpose` | Callers currently queued on an account's api lock |
| `haruki_sekai_login_lock_wait_seconds` | histogram | `region`, `purpose` | Time a caller waited for an account's login lock (relogins, logins before first use, egress probes; taken before the api lock) |
| `haruki_sekai_login_lock_waiters` | gauge | `region`, `purpose` | Callers currently queued on an account's login lock |
| `haruki_sekai_image_slot_wait_seconds` | histogram | `region`, `purpose` | Time a CP image fetch waited for its account's image slot (before it queues for the api lock) |
| `haruki_sekai_image_slot_waiters` | gauge | `region`, `purpose` | Image fetches currently queued on an account's image slot |
| `haruki_sekai_game_api_requests_total` | counter | `region`, `endpoint`, `outcome` | Game API calls executed on this node's client, recovery included. `outcome` is `ok` or the error kind |
| `haruki_sekai_game_api_duration_seconds` | histogram | `region`, `endpoint` | Duration of those calls (retries and recoveries included) |
| `haruki_sekai_game_http_requests_total` | counter | `region`, `route`, `exchange`, `result` | Every HTTP request this node sent to the game API host (`client::transport`, the one place they are sent): each network retry, login, standby/failback probe, metadata read and image counts once. `route` is the egress route it went out on (`default` without `egress`); `exchange`: `api` (game calls and CP master splits), `image` (CP images and blobs), `login`, `metadata` (Nuverse login metadata); `result`: `2xx`, `3xx`, `4xx`, `5xx`, `other`, `network_error` (no HTTP response), `header_timeout` (headers late; raw streams and CP images). A request that could not be built (an invalid configured header) was never sent and is not counted. Per route, this is the request rate and answer mix an egress IP shows |

Lock `purpose`: `call` (a game API call), `image` (a CP image fetch), `first_use` (a login
before first use or after an egress switch), `recovery` (a 403/426 relogin and the version
read after it), `load` (an account load's login), `version_check`, `failover` (standby probes
after a route failure), `failback` (the primary check), `credential` (a Provider credential
swap). The lock metrics are per region, not per account: account keys are not bounded label
values. A wait long in `call` with a `recovery` or `failover` waiter at the same time is a
call queued behind a relogin.

`endpoint` is one of `profile`, `system`, `information`, `ranking`, `ranking_border`,
`housing_competition`, `custom_music_score`, `mysekai_photo`, `master` (CP master
splits), `login_metadata`, `other`.

### Region router (`haruki-sekai-api`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_router_requests_total` | counter | `region`, `target`, `kind`, `outcome` | Attempts per target. `kind`: `api` / `image`; `outcome`: `ok`, `target_fault` (failed over, counts toward the breaker), `game_error` (returned as is), `identity_gate` (a target fault the peer answered with `x-haruki-gate: identity`: returned as is, not handed to the next target, not counted by the breaker) |
| `haruki_sekai_router_fallbacks_total` | counter | `region`, `target` | Calls served by a target other than the top-priority one (it failed over, or its breaker was open). On a standby node whose master is the top target this is the local serving rate |
| `haruki_sekai_router_breaker_state` | gauge | `region`, `target` | 0 closed, 1 open, 2 half-open (cooldown over, the next call probes it) |
| `haruki_sekai_router_breaker_opens_total` | counter | `region`, `target` | Breaker (re-)openings |
| `haruki_sekai_internal_standby_refusals_total` | counter | `region`, `endpoint` | Peer calls a standby region refused (`docs/internal-protocol.md`, "Standby regions"). `endpoint`: `sekai_api`, `sekai_image`, `login_probe`, `game_stream`. Anything above 0 means a peer is configured to send game calls to a standby |

### API response cache (`haruki-sekai-api`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_api_cache_requests_total` | counter | `region`, `cache`, `result` | Cached-endpoint requests. `result`: `hit` (fresh), `stale` (served stale, refresh started), `miss` (no usable entry; also every request when Redis is off), `bypass` (`?cache=false`), `disabled` (no window for the endpoint, e.g. a lottery housing list) |
| `haruki_sekai_api_cache_coalesced_total` | counter | `region`, `cache` | Requests that joined another request's in-flight upstream call |

`cache`: `profile`, `system`, `information`, `ranking_top100`, `ranking_border`,
`housing_list`, and `public_image` (the unauthenticated image routes' single-flight and
in-memory cache: `hit` or `miss`, never Redis; only the custom music score is kept in memory,
so thumbnails never `hit`). A request whose `{server}` segment is not a known region is
not counted.

### Master producer (`haruki-sekai-api`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_master_runs_total` | counter | `region`, `result` | Update checks: `ok` (new master data written), `no_change`, `failed`, `backoff` (a new version whose production failed before and is held back: the check logged in but downloaded nothing; waits 1 min doubling to 30 min per version), `maintenance` (the version-check login found the game under maintenance: not a failure, see below). A check skipped because one is still running is not counted |
| `haruki_sekai_master_last_run_timestamp_seconds` | gauge | `region` | Unix time the last check finished |
| `haruki_sekai_master_last_result` | gauge | `region`, `result` | 1 for the last check's result, 0 for the others |
| `haruki_sekai_master_run_duration_seconds` | histogram | `region` | Check duration |
| `haruki_sekai_master_data_version_info` | gauge | `region`, `data_version` | 1 for the region's data version (its version file's): read from the version file at startup and at every check and sync, and set by every publish, so it is there right after a restart. The version it replaced drops out of the output (see Labels, info metrics). Also on a node that only syncs the region |
| `haruki_sekai_master_download_bytes_total` | counter | `region` | Encrypted master payload bytes downloaded (CP splits, Nuverse blob) |
| `haruki_sekai_master_failures_total` | counter | `region`, `step` | Failed checks by where they failed: `version_file` (the version file could not be read), `version_check` (the login probe), `download` (download or decode), or the publish stage (`exports`, `prune`, `version`; `updater::publish`) |
| `haruki_sekai_master_consecutive_failures` | gauge | `region` | Checks that failed in a row (a held-back `backoff` check and a `maintenance` check neither add nor reset; `ok`/`no_change` resets). Set after every check |
| `haruki_sekai_master_backoff_until_timestamp_seconds` | gauge | `region` | Unix time a failing version is attempted again; 0 when nothing is held back. Set after every check |
| `haruki_sekai_asset_updater_calls_total` | counter | `region`, `outcome` | Asset-updater notifications (they run in the background, so the master never waits for them): `ok`, `error_status` (a non-2xx other than 409), `disabled` (409 "is disabled", not retried), `busy_gave_up` (409 after every retry), `network_error`, `already_running` (that version's calls were still running; not started again), `superseded` (a newer asset version stopped the older one's calls) |

### Master sync (`haruki-sekai-api`, `master_registry`)

A node that pulls a region from its owner (`servers.<region>.master_sync`).

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_master_syncs_total` | counter | `region`, `result` | Sync cycles (webhook, poll, registry refresh): `synced` (a bundle was pulled and published), `up_to_date` (nothing new; the export backfill and git may still have run), `skipped` (another sync of the region was running; it picks the trigger up), `failed` |
| `haruki_sekai_master_sync_failures_total` | counter | `region`, `step` | Failed cycles by step: `owner_version` (the owner's version file could not be read), `identity` (following the owner's app identity), `bundle` (download or unpack), `publish` (the publish pipeline: exports, prune, ingest, version) |
| `haruki_sekai_master_sync_duration_seconds` | histogram | `region` | Cycle duration (skipped cycles not included) |
| `haruki_sekai_master_sync_bundle_bytes_total` | counter | `region` | Bundle bytes received from the owner (as sent: compressed when negotiated), a broken download included |
| `haruki_sekai_master_sync_last_success_timestamp_seconds` | gauge | `region` | Unix time the last cycle ended without failing (`synced` or `up_to_date`) |

The same state is on `/health` under `producers` (informational; it never changes `status`):
per region `lastCheckAt`, `lastResult`, `lastSuccessAt`, `lastError` (`step`, `kind`, `at`),
`consecutiveFailures`, `backoffUntil` (unix ms) and the last published `dataVersion`.

Game maintenance is not a producer failure. While the version-check login gets
`UnderMaintenance` (the game's 503; for a remote-account producer, the account node's
`kind: under_maintenance`), each check ends `maintenance`: `lastResult: "maintenance"`,
no `master_failures_total`, `consecutiveFailures` and `lastError` stay as they were (a
failure streak from before the maintenance neither grows nor resets), and the per-version
backoff is neither started nor extended. The check still runs every tick, and the producer
logs one warning when the checks start finding maintenance and one line when they stop, not
one per check. A real failure after the maintenance counts as usual. So the alerts below do
not fire for a maintenance; a maintenance that lasts unusually long shows as
`haruki_sekai_master_last_result{result="maintenance"} == 1`.

### Registry (`master_registry`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_registry_publishes_total` | counter | `region`, `kind`, `outcome` | Publish attempts: `kind` `master` (the master directory published) or `app_identity` (`current` re-recorded with a new app identity, files unchanged; checked on every refresh and after an override is set or cleared); `outcome` `published` (new `current`), `unchanged`, `failed` |
| `haruki_sekai_registry_last_publish_timestamp_seconds` | gauge | `region` | Unix time `current` last changed (either kind). Set at startup from the recorded `current` (its `generatedAt`), so it survives a restart |
| `haruki_sekai_registry_blob_read_errors_total` | counter | `op` | `pg` blob store read failures (`file`: one blob, served from disk when possible; `bundle`: a manifest's blobs) |

### Ingest (`master_ingest`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_ingest_runs_total` | counter | `target`, `region`, `result` | Per-target outcome of a region run: `up_to_date`, `ingested`, `busy`, `skipped`, `failed`, `waiting` (`ingest.source: local` only: the master directory is mid-update) |
| `haruki_sekai_ingest_last_run_timestamp_seconds` | gauge | `target`, `region` | Unix time of the last run for that target |
| `haruki_sekai_ingest_rows_written_total` | counter | `target`, `region` | Rows written by runs that committed (a failed staged run's committed tables are not counted) |
| `haruki_sekai_ingest_run_duration_seconds` | histogram | `region` | Duration of a region run (all targets) |

### Nuverse restoration (any binary that decodes Nuverse data)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_nuverse_unmapped_master_keys_total` | counter | — | Distinct master tables seen without an entry in the schema bundle whose rows are positional arrays (they pass through without field names); tables whose rows arrive as objects carry their names and are not counted. Once per key per process |
| `haruki_sekai_nuverse_unmapped_array_positions_total` | counter | — | Non-null values in a record array at positions its schema has no field for (the array is longer than the schema, or has a gap): they are dropped |
| `haruki_sekai_nuverse_schema_bundle_info` | gauge | `region`, `game_version` | 1 for the `gameVersion` of the schema bundle the region restores with now (`unknown`: a bundle file no `manifest.json` names by its sha256, next to it, in a set of its directory or of `Data/structures`); the one that schema restored with before it switched drops out of the output (see Labels, info metrics; per schema: a second schema of the region, such as the master producer's, does not retire a bundle the other still uses) |
| `haruki_sekai_nuverse_schema_stale` | gauge | `region` | 1 while the bundle's `gameVersion` major.minor is below the major.minor of the data version the region sends (`X-Data-Version`; a master being produced does not move it) (records whose keys moved are mislabelled), 0 otherwise or when the bundle's version is unknown; set once a data version is seen |
| `haruki_sekai_nuverse_schema_reloads_total` | counter | `region`, `result` | Reselections of a directory-mode region after its version moved to another major.minor (or a second-best choice's retry fell due): `switched` (another set loaded), `kept` (the loaded set is still the best), `failed` (one per set that could not be loaded and was passed over, at startup too, or one when no set could be chosen: the loaded set stays; retried after 60 s) |

The two counters also log one warning per key (table or record schema) per process, naming
it. Either rising, or `haruki_sekai_nuverse_schema_stale == 1`, means the schema bundle is
behind the game: add a bundle set for the new version (`docs/nuverse-schema-guide.md`).

### Auth (`haruki-sekai-api`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_auth_requests_total` | counter | `method`, `result`, `reason` | Verdicts on authenticated routes (`/api`, authenticated `/image`) while a scheme is enforced; open mode counts nothing. `method`: `simple_jwt` (`x-haruki-sekai-token`), `hydra` (`Authorization: Bearer`), `none` (no header of an enabled scheme). `result`: `accepted` (`reason` `ok`) or `rejected`. `reason` of a rejection: `missing_token`, `invalid_header`, `unsupported_scheme`, `invalid_token` (signature, algorithm, key id, issuer, audience, token type, ...), `expired`, `invalid_payload`, `unknown_user`, `invalid_credential`, `server_not_granted` (no grant for the region), `client_not_allowed`, `insufficient_scope`, `keys_unavailable` (Hydra has no signing keys: 503), `inactive_token` (an opaque token the introspection endpoint calls inactive: revoked, expired or unknown), `introspection_unavailable` (the introspection endpoint failed or every call slot stayed busy: 503), `database_error` (500); a refusal without a fixed reason falls back to `unauthorized`, `forbidden`, `server_error` or `other` |

### Egress relay (`egress_relay`)

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `haruki_sekai_relay_tunnels_total` | counter | `result` | Connections by how they ended before or at the tunnel: `established`, `closed` (closed before sending a byte: a TCP port probe; nothing is answered), `unauthorized` (407: missing or wrong relay token), `bad_request` (400, 405, 408: not a `CONNECT`, a broken, oversized or late head), `forbidden` (403: target not in `allow_hosts`), `unreachable` (502), `timeout` (504: dial timeout), `over_capacity` (refused at the tunnel limit), `error` (the connection failed while its head was read). `GET /metrics` is not counted |
| `haruki_sekai_relay_open_tunnels` | gauge | — | Tunnels open now |
| `haruki_sekai_relay_dial_seconds` | histogram | `result` | Time to connect to the game host: `ok`, `unreachable`, `timeout` |
| `haruki_sekai_relay_bytes_total` | counter | `direction` | Bytes tunnelled: `upstream` (account node to game), `downstream` (game to account node); counted when the tunnel ends |

## Histogram buckets

- `haruki_sekai_game_api_duration_seconds`, `haruki_sekai_api_lock_wait_seconds`,
  `haruki_sekai_login_lock_wait_seconds`, `haruki_sekai_image_slot_wait_seconds`,
  `haruki_sekai_relay_dial_seconds`: 5 ms … 60 s
- `haruki_sekai_master_run_duration_seconds`, `haruki_sekai_master_sync_duration_seconds`,
  `haruki_sekai_ingest_run_duration_seconds`: 0.5 s … 30 min

## Suggested alerts

- `haruki_sekai_egress_gate_closed == 1` for a few minutes
- `rate(haruki_sekai_login_attempts_total[5m])` well above its baseline (a relogin loop is
  what got an egress IP refused on 2026-11-12)
- `haruki_sekai_router_breaker_state == 1`
- `increase(haruki_sekai_master_sync_failures_total[1h]) > 0`, or
  `time() - haruki_sekai_master_sync_last_success_timestamp_seconds` far above the poll cron
- `rate(haruki_sekai_auth_requests_total{reason=~"keys_unavailable|introspection_unavailable|database_error"}[5m]) > 0`
- `increase(haruki_sekai_relay_tunnels_total{result=~"unreachable|timeout|over_capacity"}[15m]) > 0`
- `increase(haruki_sekai_internal_standby_refusals_total[15m]) > 0` (a peer forwards to a
  standby)
- `haruki_sekai_master_last_result{result=~"failed|backoff"} == 1` for several checks, or
  `time() - haruki_sekai_master_last_run_timestamp_seconds` far above the cron interval, or
  `haruki_sekai_master_consecutive_failures >= 3`
- `increase(haruki_sekai_asset_updater_calls_total{outcome=~"busy_gave_up|network_error|error_status"}[1h]) > 0`
- `increase(haruki_sekai_nuverse_unmapped_array_positions_total[1h]) > 0`
- `haruki_sekai_nuverse_schema_stale == 1`
- `increase(haruki_sekai_nuverse_schema_reloads_total{result="failed"}[1h]) > 0`

## Log context

Console lines logged inside a span carry the span's fields after their own
(`crates/sekai-http/src/logging.rs`). Two spans exist, both with bounded values only:

- `haruki-sekai-api` runs every HTTP request (public listener and `internal_listen`) in a
  `request` span whose one field, `path`, is the **route template** the request matched,
  e.g. `path=/api/{server}/{user_id}/profile` or `path=/internal/sekai-api`, and
  `path=<unmatched>` for a request no route matched (404). Never the request URI: no player
  ids, no query strings. `master_registry`, `master_ingest` and `egress_relay` open no
  request span.
- A decoded game call (`SekaiClient::get_game_api`, `post_game_api_body`) adds its
  `[REGION]` tag and `endpoint=<kind>` (the `endpoint` label of
  `haruki_sekai_game_api_requests_total`: `profile`, `ranking`, `system`, ..., `other`), never
  the game path. A call made for a request shows both, innermost first:
  `... endpoint=profile path=/api/{server}/{user_id}/profile`.

Log-based alerts should therefore match on templates, e.g.
`path=/api/{server}/event/{event_id}/ranking-top100`.
