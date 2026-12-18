# Public API authentication

`haruki-sekai-api` authenticates the callers of its public routes: every `/api/{server}/...`
route and `/image/{server}/mysekai/...`. `/health`, the hash-addressed CP image routes and
`/internal/*` (its own tokens, [internal-protocol.md](internal-protocol.md)) are not affected.
The code is `src/auth.rs` and `src/auth/`; the config is resolved by `Config::auth_settings`
(`src/config/auth.rs`).

## Schemes

| Scheme | Header | Checked against | Switch |
|---|---|---|---|
| simple JWT | `x-haruki-sekai-token: <jwt>` | HS256 with `backend.sekai_user_jwt_signing_key`; `uid` / `credential` must match a `sekai_users` row granted the server in `sekai_user_servers` | `auth.simple_jwt.enabled` |
| Hydra OAuth2 | `Authorization: Bearer <jwt>` (or an opaque token, with introspection on) | the issuer's signing keys (JWKS), locally; `iss`, `exp`, `nbf`, `aud`, access token (never an ID token), client, scopes. An opaque token: the issuer's introspection endpoint, then the same checks | `auth.hydra.enabled` (`auth.hydra.introspection.enabled`) |

Each scheme is switched on its own. Both on, a request is checked by the scheme of the header it
sends:

1. `x-haruki-sekai-token` present and simple JWT on: simple JWT decides.
2. Otherwise `Authorization` present and Hydra on: Hydra decides (`Bearer`, case-insensitive;
   any other scheme is `401 Unsupported authorization scheme`).
3. Otherwise `401 Missing token`. A header of a scheme that is off is ignored.

A token a scheme refuses is answered at once (401 or 403) and never tried against the other
scheme. With both headers, simple JWT decides.

Refusals use the API's error body, `{"result":"failed","status":<code>,"message":"..."}`:

| Status | Message | When |
|---|---|---|
| 401 | `Missing token` | no header of an enabled scheme |
| 401 | `Invalid token header` | the header is not text |
| 401 | `Invalid token: <reason>` | bad signature, malformed, expired, wrong `iss` / `aud`, unknown key id, an ID token or no `client_id` (Hydra), ... |
| 401 | `Invalid token payload`, `User not found`, `Invalid credential` | simple JWT, as before |
| 403 | `Not authorized for this server` | simple JWT: no grant for the server; Hydra: no region scope |
| 403 | `Insufficient scope` | Hydra: a required scope is missing |
| 403 | `Client not allowed` | Hydra: `allowed_client_ids` is set and does not name the token's `client_id` |
| 500 | `Database error` | simple JWT: the users database cannot answer (fail-closed) |
| 503 | `Token signing keys unavailable` | Hydra: no signing key has ever been loaded (no fetch worked, no disk cache) |
| 503 | `Token introspection unavailable` | Hydra with introspection: an opaque token, and the introspection endpoint did not answer (unreachable, timeout, non-2xx, not JSON) |

The handlers see the caller as the `Option<AuthUser>` request extension: `id` is the simple JWT
`uid`, or the Hydra token's `sub` (else `client_id`); `credential` is empty for Hydra.

## Open mode

Neither scheme on is open mode: every authenticated route is public and tokens are not even read.
It is deliberate (a deployment opts into auth), but loud: the startup log carries a banner with
`OPEN MODE`, and `/health` gets `"auth":{"mode":"open"}`. With Hydra on, `/health` reports its keys
instead (`"auth":{"mode":"enforced","hydra":{"keys":2,"source":"remote","lastRefreshAt":...}}`,
plus `lastFailureAt` while the last fetch failed). A node with only simple JWT has no `auth`
field: its `/health` is unchanged. The field never changes `status`.

Open mode only ever comes from the configuration (both schemes off, `Auth::from_settings`) or an
explicit `Auth::open()`. For code that embeds the API as a library, `Auth::default()` (and so
`AppState { auth: Default::default(), .. }`) and `Auth::new(None, None)` refuse every
authenticated request with `401 Missing token` and add no `/health` field.

## Configuration

```yaml
auth:
  simple_jwt:
    enabled: true          # absent: derived (below)
    leeway_secs: 60        # clock-skew allowance of exp (0 to 3600)
  hydra:
    enabled: true
    issuer: "https://portal.example/"   # the tokens' iss, compared exactly
    jwks_url: ""                         # default: issuer + .well-known/jwks.json
    audience: ["sekai-api"]              # one must be in aud; empty: aud not checked
    required_scopes: ["sekai"]           # all of them, in scp (list) or scope (string)
    region_scope_template: "sekai:{region}"  # empty: every region
    allowed_client_ids: []               # accepted client_id values; empty: any client
    algorithms: ["RS256", "ES256"]       # asymmetric only
    jwks_cache_path: "Data/auth/hydra_jwks.json"  # "": no disk cache
    jwks_refresh_secs: 300
    jwks_min_refresh_secs: 30
    jwks_timeout_secs: 5
    leeway_secs: 60                      # clock-skew allowance of exp and nbf (0 to 3600)
    introspection:                       # opaque access tokens (below); off by default
      enabled: false
      url: ""                            # e.g. Hydra's admin .../admin/oauth2/introspect
      token: ""                          # bearer for the endpoint, if any (token_env / token_file)
      timeout_secs: 5
      cache_secs: 60                     # answers reused this long (an active one never past exp); 0: none
      cache_max_entries: 10000           # active answers kept (inactive ones: a tenth of this, apart)
      max_concurrent: 16                 # calls to the endpoint at once; busy past 1 s: 503
      token_prefix: ""                   # e.g. "ory_at_": other opaque tokens are refused unasked
```

`leeway_secs` is per scheme and defaults to 60 s, the allowance both schemes always used, so a
file without it behaves as before. 0 means none; more than 3600 is a startup error for a scheme
that is on.

### Files without an `auth` section

They run exactly as before: simple JWT is on when `database.enabled` is true and
`backend.sekai_user_jwt_signing_key` is not empty, otherwise the API is open. The same derivation
applies while `auth.simple_jwt.enabled` is left out, so adding a `hydra` block never switches
simple JWT off. Setting `enabled` replaces the derivation: `false` turns simple JWT off even with
a key and a database, `true` requires both.

The users database stays fail-closed: with `database.enabled` it must be reachable at startup (or
the API does not start), and a users database that cannot answer later is a `500 Database error`,
except for grants still in the Redis cache.

### Startup errors

A scheme that is enabled but cannot work stops the start, `strict_config` or not, before any
listener is bound or account logs in (it must never quietly run the API open):

- `simple_jwt.enabled: true` with an empty signing key, `database.enabled: false` or an empty
  `database.dsn`
- `hydra.enabled: true` with an empty or non-http(s) `issuer`; a `jwks_url` that is set but is
  not an http(s) URL (an empty `jwks_url` is not an error: it defaults to the issuer without its
  trailing `/` plus `/.well-known/jwks.json`); none of `audience`, `required_scopes`,
  `region_scope_template` and `allowed_client_ids` (every token the issuer signs, for any client,
  would pass); a `region_scope_template` without `{region}`; an empty or unknown `algorithms`
  entry (HMAC and `none` are never accepted); a zero interval or timeout
- `hydra.introspection.enabled: true` with an empty or non-http(s) `url`, a zero `timeout_secs` or
  `max_concurrent`, or `cache_max_entries: 0` with a non-zero `cache_secs`
- a scheme that is on (simple JWT derived or enabled, Hydra enabled) with a `leeway_secs` above
  3600

Each is logged as `Auth config problem: <setting>: <what is wrong>`. The derived (legacy) case
keeps its startup warnings (`Config problem: ...`, [configuration.md](configuration.md)).

## Simple JWT

- HS256 only, with `backend.sekai_user_jwt_signing_key` (`_env` / `_file` work as for every
  secret).
- `exp` is checked only when the token has one (`simple_jwt.leeway_secs`, default 60 s); a token
  without `exp`, or with `"exp": null`, never expires. Before 7.0.0 `exp` was ignored: a token
  that carries a past `exp` is now refused with `401 Invalid token: ExpiredSignature`.
- No other registered claim is required; a token carrying `aud` is refused (unchanged).
- A granted check is cached in Redis for 300 s under
  `haruki_sekai_api:<uid>:<server>:<credential>`, so revoking a grant or a user takes up to five
  minutes. Failed checks are never cached; a Redis error reads as a miss.

## Hydra

Hydra should issue JWT access tokens (`strategies.access_token: jwt`): they are checked locally,
with no call to the portal per request. Opaque tokens (Hydra's default strategy) are accepted only
with introspection on ([Opaque tokens](#opaque-tokens)). A JWT is accepted when:

1. its header `typ`, when present, is an access token's: `JWT` (Hydra) or `at+jwt` (RFC 9068),
   case-insensitive, with or without `application/`;
2. its header `alg` is in `algorithms` and its `kid` names a key in the issuer's JWKS (a key whose
   JWK names an `alg` must be used with exactly that one);
3. the signature verifies;
4. `iss` equals `issuer`, `exp` is present and not past, `nbf` (if any) is not in the future
   (`hydra.leeway_secs` each, default 60 s);
5. with `audience` set, `aud` is present and names one of them;
6. it is an access token, not an OpenID Connect ID token (below): it has a non-empty `client_id`
   and none of `nonce`, `at_hash`, `c_hash`;
7. with `allowed_client_ids` set, its `client_id` is one of them (else `403 Client not allowed`);
8. every `required_scopes` entry is in `scp` (Hydra's list) or `scope` (RFC 9068 string);
9. with `region_scope_template`, the template with `{region}` replaced by the called region
   (`jp`, `en`, `tw`, `kr`, `cn`) is among the scopes. Without it, a token that passes 1 to 8 may
   call every region.

### Opaque tokens

With `hydra.introspection.enabled`, a Bearer token whose header does not decode as a JWT (Hydra's
opaque tokens look like `ory_at_<...>.<...>`) is sent to `introspection.url` (RFC 7662: `POST`,
form `token=<token>`, with `Authorization: Bearer <introspection.token>` when that is set; Hydra's
admin endpoint `/admin/oauth2/introspect`, which must not be reachable from the internet). A JWT
never goes there, and with introspection off an opaque token is refused as before
(`401 Invalid token: ...`). The answer is accepted when:

1. `active` is true (else `401 Invalid token: token is not active`);
2. `token_use`, when present, is `access_token`: Hydra introspects refresh tokens as active too
   (else `401 Invalid token: not an access token`);
3. `iss`, when present, equals `issuer`; `exp` is present and not past, `nbf` (if any) is not in
   the future (`hydra.leeway_secs`); with `audience` set, `aud` names one of them. The refusals
   use the JWT texts (`InvalidIssuer`, `ExpiredSignature`, `Missing required claim: exp`, ...);
4. then rules 6 to 9 above, with the scopes from `scope` (space-separated): a non-empty
   `client_id`, `allowed_client_ids`, `required_scopes`, `region_scope_template`.

An endpoint that cannot answer is `503 Token introspection unavailable` (fail closed, logged,
never cached). The endpoint is called directly: no proxy from the environment, and a redirect is
not followed (it is a non-2xx answer, so a 503).

Answers, active or not, are cached for `cache_secs` under the token's SHA-256 (the token itself is
not kept), an active one never past its `exp`; so a token revoked at the portal keeps working for
up to `cache_secs` (0: every request asks).

Anyone can present a Bearer token, so the endpoint is guarded against garbage:

- With `token_prefix` set (Hydra: `ory_at_`), an opaque token without it is refused locally
  (`401 Invalid token: not a JWT nor an opaque token of the issuer`), never sent.
- At most `max_concurrent` calls run at once. A request that finds them all busy waits up to 1 s
  (at most `timeout_secs`), then gets the 503. Concurrent requests with the same uncached token
  share one call.
- Active answers are kept in their own cache (`cache_max_entries`), inactive ones apart (a tenth
  of it). Each drops its expired entries, then its oldest, when full: a flood of unknown tokens
  churns only the inactive cache and never evicts a valid token's answer.

### ID tokens are never accepted

The portal signs its OpenID Connect ID tokens with the same keys as its access tokens, and an ID
token's `aud` is the client id. With `audience` set to a client id (or not checked) an ID token
would otherwise pass. Rule 6 refuses it whatever `audience` and `issuer` say: Hydra's access
tokens always carry `client_id` (an ID token names its client only in `aud`) and never `nonce`,
`at_hash` or `c_hash`. The refusal is `401 Invalid token: an ID token is not an access token`
(or `... no client_id (not an access token)`); a `typ` such as `id_token+jwt` is `401 Invalid
token: token type "..." is not an access token` (the type is quoted as sent, cut to 32
characters). `auth_time`, `acr` and `amr` are allowed (RFC
9068 access tokens may carry them).

### Signing keys

- Fetched from `jwks_url` at startup (bounded by `jwks_timeout_secs`, a failure is logged, never
  fatal: the portal may be down while a node starts), then every `jwks_refresh_secs`, and every
  `jwks_min_refresh_secs` while no key is loaded.
- A token whose `kid` is unknown triggers one fetch (key rotation), at most once per
  `jwks_min_refresh_secs`; concurrent requests share it. A forged key id on every request
  therefore costs one fetch per interval, not one per request. Only these fetches count against
  the interval: the startup and scheduled fetches do not, so a token signed with a key the portal
  has just rotated in is not held back by a scheduled fetch (it can still be refused until the
  interval reopens when another unknown-`kid` token, a forged one included, used the interval
  first). A fetch that was already running when such a token arrived (it may predate the rotation)
  is waited for, then the token fetches on its own if the interval allows; when that running fetch
  failed, the token does not fetch again (the portal just failed to answer), so the refusal comes
  after at most one `jwks_timeout_secs`.
- Only RSA and EC keys with a `kid` that are not marked `use: enc` are used. A fetch that fails, or
  returns no usable key, keeps the keys in use; a fetch that works replaces them (a key the issuer
  retired stops validating).
- Every fetched set that differs from the last one is written to `jwks_cache_path` (atomically,
  the directory is created). At startup the cache is loaded before the first fetch, so a restart
  while the portal is unreachable keeps accepting tokens (`/health`: `"source":"disk"`). The cache
  holds public keys only. Its keys stay trusted until a fetch works: remove the file to drop a
  compromised key while the portal is down.

### Rolling out Hydra

1. Make sure the portal issues JWT access tokens with the audience and scopes you will require.
2. Add the `hydra` block with `enabled: true` next to the existing settings (simple JWT stays on,
   derived) and restart. The startup log shows `Public API auth: simple JWT on (...); Hydra on
   (...)`; `/health` shows the key count and `"source":"remote"`.
3. Callers move to `Authorization: Bearer` one by one; simple JWT keeps working for the others.
4. When no caller sends `x-haruki-sekai-token` any more, set `auth.simple_jwt.enabled: false`.
