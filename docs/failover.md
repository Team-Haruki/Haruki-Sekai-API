# Failover: egress relays and standby nodes

Two independent layers keep a region's game API calls working when the node that holds
its accounts is in trouble.

| Failure | Layer | What happens |
|---|---|---|
| The game refuses the account node's IP, or its route to the game is down | Egress failover | The account node sends game traffic through another node's IP. Accounts and sessions stay where they are. |
| The account node itself is down | Standby node | A standby that already holds the accounts serves the calls. Callers need its address as a backup. |

A relogin loop is what led to the first kind of failure on 2026-11-12 (about five logins
a second after a data update), so the client also refuses to loop: see "Login gate" and
"Login budget" below.

## Roles

| Role | Binary | Holds accounts | Config |
|---|---|---|---|
| Master | `haruki-sekai-api` | Yes, the account files | `servers.<region>.egress`, `account_sync.peers` |
| Egress relay | `egress_relay` | No | `egress_relay` |
| Standby | `haruki-sekai-api` | A pushed copy, logged out | `account_sync.receive`, `upstreams` |

One node can run a relay and a standby side by side; they are separate processes.

## Layer 1: egress failover

On the master, list the ways out for a region, primary first:

```yaml
servers:
  cn:
    egress:
      - name: local
        url: ""                      # direct from this node
      - name: relay-a
        url: "http://relay:<token>@<relay-a private ip>:9996"
      - name: relay-b
        url: "http://relay:<token>@<relay-b private ip>:9996"
    egress_failback: auto            # or manual
```

On each relay node (a config file with just this and `backend: {}`):

```yaml
egress_relay:
  listen: "<private ip>:9996"
  token: "<token>"
  allow_hosts:
    - "<the region's game API host>"
```

For Prometheus, add `backend: {internal_tokens: {metrics: "<scrape token>"}}`: the relay
then answers `GET /metrics` with that bearer on the same listener (tunnels by result, open
tunnels, dial times, bytes; `docs/metrics.md`). Without it, or when its `metrics_env` /
`metrics_file` does not resolve (a warning, not a startup error), it answers 404. Neither
`backend.internal_token` nor the relay token opens it.

How the master decides:

1. Logins fail on the active route for two accounts in a row (or game calls get no HTTP
   response at all).
2. The same account logs in once through up to two standby routes.
3. A standby accepts the login: the region moves to it. Every other session logs in again
   through the new route before its next call.
4. No standby accepts it: the route is not the problem (a stale app identity looks the
   same from every IP). The region stays, closes the login gate, and leaves the standby
   routes alone for 30 minutes.

With `egress_failback: auto` the master logs one account in through the primary every
30 minutes (doubling to 6 hours while it keeps failing) and returns when that works.

Only game API traffic follows the active route: game calls, logins, the Nuverse login
metadata and the CP images and blobs fetched with an account (which also count toward
the route's failures when they get no answer, including no response headers within 10 s;
an image is tried once). CDN downloads and public thumbnails keep
using the node's default client. `haruki_sekai_game_http_requests_total` shows every
request sent to the game per route (`docs/metrics.md`).

### Login gate

- A relogin that succeeds but is followed by the same rejection is not repeated: one
  relogin per request and error kind.
- After repeated rejections the gate closes. Logins then fail fast, with one probe let
  through per backoff (30 s, doubling to 5 min). A login that never reached the game
  (a network error) does not count: there is nothing to shed, and the region must
  recover the moment the network does.
- During a data update, calls that were sent with the old data version retry without
  logging in once another call has brought the new version in. Expect about one relogin
  per account, not one per request.
- A pushed app identity (`POST /internal/app-identity`) or an account reload that changes
  the account set (or has sessions to log in) resets the gate, so recovery is immediate once
  the cause is fixed. A reload that finds the same set with nothing to log in (the standby's
  account-watcher reload right after a push) leaves the gate and its verdict as they are.
- An account reload (an account-file change) keeps the session of every unchanged account,
  login included. Only new and changed accounts, and sessions that lost their login, log in.
- A gate closed after a standby route was refused with 426 as well (the app identity,
  through another IP) is an `identity` verdict; any other closure is `route`, including a
  403 through another route: the game refuses an IP with 403 too, and the relays may share
  a ban that a standby node's IP does not. The verdict shows as `gateReason` in
  `GET /internal/egress` (not in `/health`), and peers relaying calls through this node get it
  in `x-haruki-gate` on login-class errors (403/426) (see "Layer 2" and `docs/internal-protocol.md`, "Login gate verdict").

### Login budget

The gate stops logins that fail, and the futility rule relogins that do not cure the call.
Neither stops logins that *work* and are needed again right away: two nodes logging the
same account in turn (each login displaces the other node's session), or any loop that
relogs per request. Every region on every node therefore rations its relogins with a token
bucket (`servers.<region>.login_rate`, on by default):

```yaml
servers:
  cn:
    login_rate:
      burst: 0        # bucket size; 0 = twice the account count, at least 10
      per_minute: 6   # refill; 0 turns the budget off
```

- A relogin takes one token: a recovery (403, 426, the 426 retry after the app-update wait),
  and a login before a session's first use (after an egress switch, a standby's first call,
  a Provider account). With the bucket empty it fails at once with
  `Session expired` (a recovery reports the class it recovered from, as for any failed
  relogin), sends nothing and counts toward nothing (no failure streak, no standby probe,
  no gate). `haruki_sekai_login_throttled_total` counts these.
- Startup and account reloads are never refused (the account set bounds them), nor are the
  egress standby and failback probes (their own schedule bounds them, and they leave
  through other IPs), nor version-check logins (the producer's every-minute check and
  `/internal/login-probe`: their schedule holds them to about one a minute per region, and
  relogin demand that takes every token as it refills must not stop the producer from
  seeing new versions). The login gate still applies to them.
- `per_minute: 0` turns the budget off (logged at startup as `Login budget off`): it never
  refuses a login, whatever `burst` says (it is not "the burst, then no refill"). A negative
  or non-finite value is a config error.
- **First deploy of a release that introduces the budget:** the default is on, so write
  `login_rate: {per_minute: 0}` under every region of every node for that deploy, watch
  `haruki_sekai_login_attempts_total` and `haruki_sekai_relogins_total` for a week (what the
  budget would have to absorb), then remove the line (or set the rate you want) to switch it on:

  ```yaml
  servers:
    jp:
      login_rate: {per_minute: 0}   # first deploy only; remove after a week of observation
  ```
- The default allows a full relogin round of every account twice over (an egress switch, a
  data update right after a restart), then one relogin every 10 s. A loop at five logins a
  second gets its burst out and is then held to that rate. The gate is checked first: a
  login refused by the closed gate takes no token.

### Provider logins

Every game response is classified by one status table (`classify_status` in
`src/client/sekai_client/recovery.rs`): 200/400/404/409 octet-stream are answers, 403/426
octet-stream and an XML 403 are recovered, 503 is maintenance, a status the game never sends
(a proxy's 502/504/429) is a target fault, anything else is `Unknown`. A login of an account
from the external account provider (`account_provider: external`, Nuverse regions only) is the
one exception. It sends no session token, takes its token from the response, and checks the
status first, whatever the content type:

| Status | Result | What happens next |
|---|---|---|
| 200 | the login; its body is then read like any login's (a 200 that is not octet-stream is `Unknown`) | the token is the body's `sessionToken`, else the `x-session-token` header; neither is `UpstreamData` |
| 426 | `UpgradeRequired` | a failed login like a file account's 426; the caller's 426 recovery re-reads the version file and logs in once more |
| 503 | `UnderMaintenance` | not a route or account fault: no failure streak, no standby probe, no deferral |
| 403, 500 | `InvalidHttpStatus(<status>)`, a credential rejection | the account is re-read from the provider and, when its fingerprint changed, logged in once more; still rejected, it is deferred for a poll interval. With standby routes the failure also counts toward the route's failure streak (as a Provider login failure) |
| anything else (400, 404, 409, 502, ...) | `InvalidHttpStatus(<status>)`, a route failure | the failure streak and the standby probes, as a file account's failed login |

`InvalidHttpStatus` is a target fault: a region router fails over on it. The table is
`credential_login_status` in `src/client/sekai_client/login.rs`; the 403/500 rule is
`ProviderSource::classify_login_failure` in `src/client/credentials.rs`.

### Operating it

```bash
# State of every local region: active route, gate, last error, switches, sessions
curl -H "Authorization: Bearer $INTERNAL_TOKEN" http://<master>:9999/internal/egress

# Move a region and keep it there (no automatic failback until hold is cleared)
curl -X PUT -H "Authorization: Bearer $INTERNAL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"server":"cn","egress":"relay-a","hold":true}' http://<master>:9999/internal/egress

# Release the hold; failback resumes on its schedule
curl -X PUT -H "Authorization: Bearer $INTERNAL_TOKEN" -H 'Content-Type: application/json' \
  -d '{"server":"cn","hold":false}' http://<master>:9999/internal/egress
```

`GET /health` (no auth) lists each local region with `sessions`, `egress`, `primary`,
`gated` and `lastSuccessAt`, and reports `status: degraded` when a region has no sessions
or its gate is closed. Alert on `degraded`, and on `primary: false` if a region running on
a standby route should page someone. A `routers` map lists every region router's targets
in priority order with their breaker state (`closed`, `open`, `half_open`) and
`consecutiveFailures`; it is informational and never changes `status`.

`GET /metrics` (bearer `backend.internal_tokens.metrics` or `backend.internal_token`) has the same picture as time series: login
attempts and failures, relogins by trigger, the gate, the active route, standby/failback
probes and router fallbacks. See `docs/metrics.md`.

## Layer 2: standby node

On the master:

```yaml
servers:
  cn:
    account_sync:
      peers:
        - name: standby-a
          url: "http://<standby private ip>:9999"
          token: "<standby's internal_tokens.account_push, or its backend.internal_token>"
```

On the standby:

```yaml
backend:
  internal_token: "<token the master pushes with>" # or internal_tokens.account_push
servers:
  cn:
    enabled: true
    account_dir: "./Data/accounts/cn"     # owned by the push; starts empty
    account_sync:
      receive: true
    local_priority: 10
    upstreams:
      - name: master
        url: "http://<master private ip>:9999"
        token: "<master's internal_tokens.game_relay, or its backend.internal_token>"
        priority: 0
```

- The master pushes its whole account set at startup, after every account-file change,
  and every 10 minutes. Nothing can pull accounts from the master.
- **The push carries the account credentials and the standby's token in the request.**
  Like every node-to-node call in this service it is plain HTTP by default, so the peer
  URL must be an address on an encrypted overlay (a VPN such as WireGuard), or an
  `https://` URL. A private IP on an unencrypted network is not enough. Redirects are
  refused, so a peer cannot bounce the account set elsewhere.
- Removing every account file on the master clears the standby's copy too. A missing
  account directory or files with no usable account do not: that looks like a broken
  mount, and the standby keeps what it has.
- The standby stores the set in `synced-accounts.json` (owner-only), loads nothing else
  from that directory, and does not log in. A push that changes some accounts keeps the
  sessions of the others, so an account that logged in to serve a call keeps its login.
- A call that reaches the standby goes to the master first. Only when the master cannot
  serve it does the standby log an account in and serve the call itself. "Cannot serve"
  is a target fault: the master's sessions, accounts or route failed (a relogin that did
  not work included, and a proxy's 502/504/429). Game maintenance is not: it is returned to
  the caller, also when the master ran into it while logging in again, because the
  standby would be in maintenance too. When the master
  is back, calls go to it again and its sessions log in again on their next use.
- Nor is a master whose login gate is closed with the `identity` verdict
  (`x-haruki-gate: identity` on a 403/426 error): its egress failover saw the game refuse
  the same account with 426 (the app identity) through another IP too, so the standby would be refused alike and its logins would
  displace the master's sessions. The standby returns the master's error instead. A gate
  closed with `route` (the master's IP may be the problem: no egress relays, none reached
  the game, or they were refused with 403, which an IP ban shared by the relays explains),
  no header, any other error class, and a master that is down still fail over to the standby
  exactly as before; that is the standby's job for regions without egress relays.
- The standby serves only its own callers. For a region it receives, it refuses peers'
  `/internal/sekai-api`, `sekai-image`, `login-probe` and `game-stream` with a
  `no_client` envelope, which a peer's router treats as a target fault and moves past.
  Account pushes, app identity pushes, master reads and `GET`/`PUT /internal/egress` keep
  working, so an operator can still move or hold the standby's route while it serves
  through a primary IP ban. So the master never lists the standby in its
  `upstreams` or `master_remote_source` (the master warns at startup when it does); see
  `docs/internal-protocol.md`, "Standby regions".
- The tokens above can be narrowed to one capability each (`docs/internal-protocol.md`):
  the master pushes with the standby's `internal_tokens.account_push`, and the standby
  forwards with the master's `internal_tokens.game_relay`. The legacy `internal_token`
  keeps working for both until it is removed.
- The standby needs the region's AES keys, version file and (Nuverse) schema bundle like
  any node that serves the region. App identity pushes must reach it too: add it to the
  registry's `account_nodes`. A version file some other process keeps current on the
  standby (an external sync timer) is applied when the standby re-reads it: on every 426
  recovery, or at once through an app-identity push. Its data/asset versions move the
  request headers only when they differ from the ones last applied, so versions a relogin
  supplied are never taken back by a lagging file (`VersionState`, AGENTS.md "Version
  Identity").

### Master restart and session displacement

A master restart (about 10 s) while the standby's router keeps calling plays out like this:

1. The master target fails (connection refused); after 3 failures its breaker opens for
   30 s and the standby serves, logging in each account it uses (first use, rationed by its
   login budget). Each such login displaces the master's session for that account.
2. A restarted master with file accounts logs every account in at startup (sessions live
   in memory only), which displaces the standby's sessions. A region whose accounts come
   from the external account provider (CN, TW and KR on the production master) logs
   nothing in at startup: each account logs in on its first use (the standby's half-open
   probe relayed to it, or a direct caller's call), once, rationed by the master's login
   budget, and that login displaces the standby's session for that account only.
   Accounts nobody uses after the restart cost nothing.
3. Until the breaker's cooldown ends, the standby keeps serving its callers locally while
   the master serves its own (direct) callers on the same accounts: each finds its session
   displaced by the other's last login and logs in again (ping-pong). Both login budgets
   bound this: once the standby's is spent, its relogin fails fast and its router hands the
   call to the master (the last resort behind an open breaker), whose session is valid; the
   breaker closes and the standby's sessions go unused. Futility can close the master's
   gate meanwhile if a relogin is displaced before its retry; any working call reopens it.
4. After the cooldown the next call is the half-open probe. The master serves it from its
   startup sessions (Provider regions: a first-use login for the account it lands on, if
   that account has not been used since the restart): no relogin, and from then on the
   standby does not log in.

When the master did not restart but was unreachable from the standby (a partition), it
logs in again only the accounts the standby displaced, once each, on their next use.

What remains: a restart logs every file account in on the master (Provider accounts: one
first-use login per account in use), and up to 30 s of
standby serving can each cost one relogin per account in use on both nodes, within the
budgets. The fault-injection tests in `src/client/sekai_client/tests/cluster.rs` pin these
counts.

Callers reach the standby only if they know its address. Each caller needs the standby's
URL as a backup that is used when the master's address does not answer.

When the master moves its `/internal` endpoints to a separate listener
(`backend.internal_listen`), the standby's `upstreams` entry for it must move too, without a
gap, or the standby logs the accounts in meanwhile: follow "Rollout without a gap" in
`docs/internal-protocol.md`.
