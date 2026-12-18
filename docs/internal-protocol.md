# Node-to-node protocol (`/internal`)

Haruki nodes talk to each other over `/internal/*` on the API listener (`backend.port`), or
only on a separate internal listener when `backend.internal_listen` is set (see "Separate
internal listener" below).
Everything about it lives in `crates/sekai-internal`: the bodies (`dto.rs`), the paths and
which capability each endpoint needs (`paths.rs`), the token check (`auth.rs`) and the typed
client every caller uses (`client.rs`). The exact wire bytes are pinned by the golden tests in
`src/api/wire_tests.rs` against `src/testdata/wire/`.

Reach it over a private network only (VPN / tailnet). Requests are plain HTTP unless the
peer URL says otherwise, and some carry credentials (`POST /internal/accounts`).

## Conventions

- **Transport status means the node.** A non-2xx answer means the node itself failed or
  refused the caller (404: the endpoint is disabled there, 401: wrong or missing token). A
  router treats it as a node fault and fails over.
- **Request and game failures are a 200 envelope**:
  `{"ok":false,"kind":"<kind>","message":"..."}` (plus `status` for an
  `invalid_http_status` / `unknown` game status). `kind` is one of the stable
  `sekai_core::ErrorKind` strings; the receiving node rebuilds the same error class from it.
- **Byte endpoints** (`sekai-image`, `game-stream`, `master/{server}/bundle`) answer a
  non-JSON content type on success, so `application/json` on a 200 is always an envelope.
  `game-stream` carries the game's own HTTP status in `x-haruki-game-status`. Its error
  envelopes use the same kinds as `sekai-api` for the same game answer (one status table
  and one recovery for both; a proxy's 502/504/429 is `invalid_http_status`).
- **Gate verdict header.** An error envelope from `sekai-api` or `sekai-image` carries
  `x-haruki-gate: identity|route` while the answering node's login gate for the region is
  closed (see "Login gate verdict" below). Callers that do not know the header, or a value,
  ignore it.
- **Protocol header.** Callers send `x-haruki-internal-proto: 1`. Receivers accept requests
  without it (nodes older than the `sekai-internal` crate do not send it).
- **Additive changes only.** Receivers ignore unknown fields and default missing optional
  ones; a new field must be optional. Never rename a field, a `kind` string or a path.

## Endpoints and capabilities

| Method | Path | Capability | Who calls it |
|---|---|---|---|
| POST | `/internal/sekai-api` | `game_relay` | region routers (`upstreams`) |
| POST | `/internal/sekai-image` | `game_relay` | region routers (`upstreams`) |
| POST | `/internal/login-probe` | `game_relay` | remote-account producers (`master_remote_source`) |
| POST | `/internal/game-stream` | `game_relay` | remote-account producers (`master_remote_source`) |
| POST | `/internal/accounts` | `account_push` | the master pushing to standbys (`account_sync.peers`) |
| POST | `/internal/app-identity` | `app_identity` | sekai-apphash, the registry (`registry.account_nodes`) |
| GET | `/internal/master/{server}/version` | `master_read` | syncers, the registry (`master_sync.source_token`) |
| GET | `/internal/master/{server}/bundle` | `master_read` | syncers, the registry (`master_sync.source_token`) |
| GET | `/internal/master/{server}/manifest` | `master_read` | consumers pinning a version |
| POST | `/internal/master-updated` | `master_notify` | the owner (`master_sync.notify`), the registry (`registry.subscribers`) |
| GET, PUT | `/internal/egress` | `egress_admin` | operators |
| GET | `/metrics` | `metrics` | Prometheus |

`game_relay` covers `login-probe` and `game-stream` as well: `game-stream` runs an arbitrary
authenticated game GET, so a separate capability would not grant less.

### Tokens

A node accepts, for each capability:

- its own token, `backend.internal_tokens.<capability>` (optional), and
- the legacy `backend.internal_token`, which keeps granting **every** capability.

A capability with neither is disabled: its endpoints answer an empty **404**, like an unknown
route. A missing or wrong bearer is an empty **401**. The check is a tower layer on the routes
(`sekai_internal::RequireCapability`), so it runs before the handler reads the body: an
unauthorized request with a malformed body is 401/404, never the JSON extractor's 4xx.
Tokens are compared in constant time.

```yaml
backend:
  internal_token: "<legacy: every capability>"
  internal_tokens:           # all optional
    game_relay: ""
    account_push: ""
    app_identity: ""
    master_read: ""
    master_notify: ""
    egress_admin: ""
    metrics: ""
```

The startup log names how each capability is enabled (`own`, `legacy`, `own+legacy`, `off`),
never a token.

On the calling side nothing new is configured: every peer entry is used for exactly one
capability (table above), so its existing `token` field is that capability's token. Set it to
the receiver's `internal_tokens.<capability>` value, or to the receiver's legacy
`internal_token` while that is still in use. There is no client-side choice between a
capability token and the legacy one: each entry sends the one token it holds. An empty peer
token sends no `Authorization` header.

The capability tokens apply only when the receiver is a haruki-sekai-api node. A
`POST /internal/master-updated` notice can also go to a `master_registry` or a
`master_ingest`, which check their own token (next paragraph), so the token of a
`master_sync.notify` or `registry.subscribers` entry depends on what the entry points at:

| Entry points at | Its `token` |
|---|---|
| a haruki-sekai-api node | that node's `internal_tokens.master_notify` (or its legacy `internal_token`) |
| a `master_registry` | that registry's `registry.token` |
| a `master_ingest` | that ingest's `ingest.webhook_token` |

`master_registry` and `master_ingest` started with the same file accept the `metrics`
token and the legacy token on their `/metrics` too; with neither set they keep using
`registry.token` / `ingest.webhook_token`. Their own `POST /internal/master-updated`
webhooks are gated by `registry.token` / `ingest.webhook_token`, unchanged.

### Rollout order

1. Upgrade every node. Nothing changes: no node has `internal_tokens` yet, so the legacy
   token is the only token and grants everything, as before.
2. On each receiving node, add `backend.internal_tokens` (keep `internal_token`). Both are
   now accepted. Restart.
3. On each calling node, switch every peer entry **that points at a haruki-sekai-api node**
   to that node's capability token:
   - `upstreams[].token` and `master_remote_source.token` to `game_relay`,
   - `account_sync.peers[].token` to `account_push`,
   - `registry.account_nodes[].token` and the sekai-apphash timer to `app_identity`,
   - `master_sync.source_token` (on API nodes and on the registry) to `master_read`,
   - `master_sync.notify[].token` and `registry.subscribers[].token` to `master_notify`,
   - Prometheus to `metrics`, operator tooling to `egress_admin`.

   Leave entries that point at a `master_registry` or a `master_ingest` alone: a
   `master_sync.notify` entry for the registry keeps `registry.token`, a
   `registry.subscribers` entry for the ingest keeps `ingest.webhook_token` (table above).
   Watch for 401s (`... returned 401` in the callers' logs).
4. Only when every caller of a node uses capability tokens (including the registry's
   `subscribers` and `account_nodes` entries for it): remove `backend.internal_token` from
   it. A capability you did not give a token is then disabled (404).

Rolling back a step means restoring the previous token values; no step changes a wire body.

## Standby regions

A region with `account_sync.receive: true` is a standby on that node: it holds the master's
accounts logged out and logs one in only when its own router falls back to the local client
(the master does not answer). That fallback calls the client directly and never goes through
`/internal`, so it is not affected by what follows.

A standby region refuses the endpoints that would make it log in on a peer's behalf:

| Refused for a standby region | Answer |
|---|---|
| `POST /internal/sekai-api`, `POST /internal/sekai-image`, `POST /internal/game-stream` | 200 envelope `{"ok":false,"kind":"no_client","message":"<region> is a standby region on this node (account_sync.receive): ..."}` |
| `POST /internal/login-probe` | 200 probe object with `ok: false`, `kind: "no_client"` and the same message |

`no_client` is what a node that does not serve the region at all answers, so every caller,
of any version, treats it as a target fault: a region router moves on to its next target
(and counts it toward that target's breaker), a remote-account producer fails that check.
Nothing on the standby logs in. Every other endpoint works as before for a standby region:
`POST /internal/accounts`, `POST /internal/app-identity`, the master reads,
`POST /internal/master-updated`, `GET /internal/egress`, `PUT /internal/egress` and
`/metrics`. The egress switch stays open on purpose: it is the operator's control
(`egress_admin`), it logs nothing in (it only makes sessions log in again through the new
route on their next use), and a standby that serves through a primary IP ban may need its
route moved or held without a restart. The check reads only the node's own config
(`servers.<region>.account_sync.receive`); a region that is not a standby is unaffected,
and neither is a region on an external `account_provider`, where `receive` has no effect
(it logs in with the provider's sessions like a master and refuses pushes).

A master must therefore never send game calls to its standby. At startup a node warns about
every `upstreams` entry and `master_remote_source` whose URL is one of the same region's
`account_sync.peers`. Each refusal is logged (warn) and counted in
`haruki_sekai_internal_standby_refusals_total{region,endpoint}`.

## Login gate verdict

A node whose login gate for a region is closed (`client::egress`) fails the calls it relays
for peers with the gate's cached error, which is a target fault: on its own that sends the
caller's router to its next target, a standby that logs the same accounts in. When the
cause is what every node shares, the standby is refused the same way and its logins
displace the node's sessions. So the relayed error envelope (`POST /internal/sekai-api`,
`POST /internal/sekai-image`, body unchanged) carries the gate's verdict in a response
header, `x-haruki-gate` (`sekai_internal::GATE_HEADER`), while the gate refuses logins and
the error is login-class (`session_error`, `upgrade_required`: the class the gate refuses
with). Any other error (a network error on a still-valid session, `internal`, `no_account`)
carries no header and fails over as before:

| Value | When | A router receiving it |
|---|---|---|
| `identity` | The node's egress failover logged the same account in through another route (another IP) and the game refused it there with 426 (the app identity) | Returns the error to its caller: not handed to the next target, not counted by the breaker (`haruki_sekai_router_requests_total{outcome="identity_gate"}`) |
| `route` | Any other closure: a region without egress routes, standby routes that never reached the game (or were resting), a 403 through another route (an IP ban the relays share explains it too), futile relogins | Fails over, as without the header |

The verdict moves from `route` to `identity` while the gate stays closed and the evidence
comes in, never back; it disappears with the gate. Without the header (gate open, an older
node, a node that is down or unreachable) a target fault fails over exactly as before, so a
standby still covers a primary whose own IP is refused, and a primary that is down. A
game-level error (maintenance, 404) stays a game error whatever the header says, and a router
honours `identity` only on a login-class error (`session_error`, `upgrade_required`).
`GET /internal/egress` shows the same verdict as `gateReason`; `/health` does not.

## Separate internal listener

`backend.internal_listen` (`ip:port`, optional) opens a second listener that serves
`/internal/*` and `/metrics` and nothing else. While it is set, the public listener
(`backend.host`/`backend.port`) answers **404** for those paths, as for any unknown route, and
keeps `/health`, `/image/*` and `/api/*`. Both listeners use the same connection limits
(`sekai_http::server`), the same tokens and capability checks, and stop together on
shutdown. Unset (the default), everything stays on the one listener as before.

The key applies to `haruki-sekai-api` only. `master_registry` and `master_ingest` ignore it
(with a startup warning) and keep serving their `/internal/*` and `/metrics` on their own
listener.

**Startup check.** The API checks and binds both addresses first, before any account logs in
and before the scheduler starts; the sockets start listening (accepting connections) only once
startup is done, so a caller is refused, not queued, while the node starts. `internal_listen`
must be an IP address and port (no host name) and must not claim the public listener's port on
the same address (equal, or either one a wildcard such as `0.0.0.0`). A malformed value, a
port in use or an address this host does not have (yet) stops the process with exit code 1
and an error naming the key, without a login round, so a restart policy cannot turn it into a
relogin storm. With host networking and a tailnet address, the address exists only once
tailscale is up: start the service after it (systemd `After=`/`Wants=tailscaled.service`) or
use the bridge-network form below; until then the container restarts without logging in.

### What to change on a node

- **Listener.** In a container on a bridge network set `internal_listen: "0.0.0.0:9990"` and
  publish the port on the private (VPN / tailnet) address only:
  `ports: ["<private ip>:9990:9990"]`, next to the existing public port mapping. With host
  networking set `internal_listen: "<private ip>:9990"` instead. Never publish it on
  `0.0.0.0`. A reverse proxy in front of the public port needs no change; it now gets 404 for
  `/internal/*` and `/metrics` even if it forwards them.
- **Callers.** Everything that reaches the node's `/internal/*` or `/metrics` moves to
  `http://<private ip>:9990`:

  | On | Setting | When it points at this node |
  |---|---|---|
  | any node with a region router (a standby for its master) | `servers.<r>.upstreams[].url` | always |
  | the master | `servers.<r>.account_sync.peers[].url` | this node is its standby |
  | syncers and the registry | `servers.<r>.master_sync.source_url` | this node owns the region |
  | the owner | `servers.<r>.master_sync.notify[].url` | the entry is this API node |
  | the registry | `registry.account_nodes[].url`, `registry.subscribers[]` entries | the entry is this API node |
  | remote-account producers | `servers.<r>.master_remote_source.url` | this node lends its accounts |
  | outside the service | sekai-apphash push URL, Prometheus target, operator scripts for `/internal/egress` | always |
  | timers and scripts on the node itself | e.g. CN04's `haruki-cn-upstream-version.timer` (`sync-version.py`, `POST /internal/app-identity` every minute), runbook `login-probe` / `sekai-api` probes | always: they now get 404 on the public port, and a version timer fails without a visible error |

  `/health` stays on the public listener: monitors of it need no change.

### Rollout without a gap

A standby whose master entry stops answering falls back to logging in the shared accounts, so
move a master's internal endpoints in this order:

1. Upgrade the node and its callers with `internal_listen` unset. Nothing changes.
2. On every node whose region router points at the node, add a second `upstreams` entry for
   the new address right after the old one (for example old priority 0, new 1, local 10) and
   restart it. Until the node moves, the old entry serves.
3. Set `internal_listen` on the node, publish the port, restart it. Its old entries now answer
   404, a target fault, so routers go on to the new entry instead of their local client
   (each pays one extra round trip until the old entry's breaker opens).
4. Point the remaining callers (table above) at the new address and restart them. Anything
   that missed the node meanwhile catches up on its own: account pushes repeat every 10
   minutes, a missed `master-updated` notice is covered by `poll_cron`. Re-send an app
   identity push that fell into the window.
5. Remove the old router entries from step 2.

Callers with a single URL (`master_sync.source_url`, `master_remote_source.url`, the
registry's `account_nodes` and `subscribers`, the sekai-apphash push URL, local timers) cannot
carry both addresses, so between steps 3 and 4 they get 404 from the node. That window is
expected: the registry, which is authoritative, publishes this node's masters late (its sync
fails until it is pointed at the new address), app identity pushes fail, and a monitor of
those pushes (Kuma "App Identity Refresh") may fire. Keep it short: have the new config of
those callers ready and restart them right after the node, starting with the registry.

Rolling back is unsetting `internal_listen` and restarting the node; keep the step 2 entries
until then.

## `GET /internal/master/{server}/version`

Success is the bare version file (`VersionInfo`, re-serialized in field order), not an
envelope; that body is unchanged. Every failure (unknown region, region not configured, no
`version_path`, unreadable or invalid file) is the error envelope above, like every other
endpoint. A version file never has an `ok` field, which is how a reader tells the two apart:
`sekai_internal::decode_master_version` reads both shapes (and a future success envelope
with the file as `data`), so a syncer whose owner cannot read its version file now reports
`sync source version endpoint reported io: ...` instead of a decode error.

## Adding an endpoint

1. DTOs in `crates/sekai-internal/src/dto.rs`, path and capability in `paths.rs`
   (`ENDPOINTS`), a method on `InternalClient`.
2. The handler in `src/api/internal.rs`, mapped in `internal_handler` in
   `src/api/routes.rs`. The router adds every `ENDPOINTS` entry to the group of its
   capability (the group's `route_layer` does the auth; handlers never check tokens); an
   entry without a handler panics when the router is built.
3. A golden fixture in `src/testdata/wire/`, a test in `src/api/wire_tests.rs`, and the
   route in its `ROUTES` list (a test checks `ROUTES` covers `ENDPOINTS`).
4. This table.
