# Master byte-equality fixtures

`updater::master::fixture_tests::decoded_master_matches_real_fixtures` decodes
real encrypted master payloads with the production decoder
(`MasterUpdater::decode_master_payload`: streaming decrypt, table walk, Nuverse
restoration, compact tables) and requires the resulting master directory to be
byte-identical to a known-good one, file names, file set and `contentHash`
included. It is the safety net for any change to `master_stream.rs`,
`compact.rs`, `nuverse_schema.rs`, the cryptor or the schema bundles: the git
mirrors and the registry's immutable URLs must not see a single byte move.

The fixtures are **private** and are never committed: they are the game's
master data and the case files carry the region's AES keys. Keep them on a
machine you control (an encrypted volume, not a shared host) and point the
test at them with `HARUKI_MASTER_FIXTURES_DIR`. Without that variable the test
prints a skip line and passes; it is `#[ignore]`d, so CI never runs it.

```bash
HARUKI_MASTER_FIXTURES_DIR=/secure/master-fixtures \
  cargo test --release --lib updater::master::fixture_tests -- --ignored --nocapture
```

`--release` is optional but a Nuverse payload decodes much faster.
Set `HARUKI_MASTER_FIXTURES_KEEP=<dir>` (a directory of its own, never the fixtures
directory: each `<dir>/<case>` is wiped first) to keep each decoded directory at
`<dir>/<case>/master` instead of deleting it, for example to diff the output of
two schema bundles (copy a case, point its `schema_bundle` at the other set,
and compare the two kept directories). The test
prints one summary line per case and fails with every difference it found
(missing or extra files, the first differing byte of each file with context,
`contentHash`).

## Layout

```
$HARUKI_MASTER_FIXTURES_DIR/
  jp-6.0.0.48/                 one directory per case; any name, run in name order
    case.json
    payloads/
      split-0.bin              encrypted, exactly as the game/CDN served it
      split-1.bin
    expected/
      areaItems.json           the master directory after that update
      cards.json
      ...
  cn-6.4.0.10/
    case.json
    payloads/
      nuverse.bin
    expected/
      ...
```

Directories without a `case.json` are ignored.

`case.json`:

| Key | Required | Meaning |
|---|---|---|
| `region` | yes | `jp`, `en`, `tw`, `kr` or `cn` |
| `aes_key_hex`, `aes_iv_hex` | yes | the region's game API cipher (`servers.<region>.aes_*_hex`) |
| `master_aes_key_hex`, `master_aes_iv_hex` | no | the separate master cipher, when the region config has one |
| `schema_bundle` | Nuverse | the bundle the producer used, relative to the repository root or absolute, e.g. `Data/structures/6.4.0/nuverse_schema_bundle.json` (KR: `6.0.0`) |
| `payloads` | yes | payload files relative to the case directory, in decode order: CP the suite split paths in the order the login lists them, Nuverse the single master blob |
| `ignore_expected` | no | names in `expected/` this dump does not produce (for example a table the producer's two-dump prune rule still keeps); left out of the file comparisons, included in the `content_hash` check |
| `content_hash` | no | the registry's `contentHash` for this data version. The registry hashed the producer's whole master directory, so it is checked against the decoded files plus the `ignore_expected` files (read from `expected/`) |

```json
{
  "region": "cn",
  "aes_key_hex": "<32 hex>",
  "aes_iv_hex": "<32 hex>",
  "schema_bundle": "Data/structures/6.4.0/nuverse_schema_bundle.json",
  "payloads": ["payloads/nuverse.bin"],
  "content_hash": "<64 hex from /v1/master/cn/manifests or history>"
}
```

## Capturing a case

Capture one case per region, and for Nuverse one per schema bundle family
(6.0 and 6.4). Recapture after a game update that changes the payload shape.

**Expected directory.** The region's master git mirror at the commit of that
data version. `GET /v1/master/{region}/history` lists each publish with its
`dataVersion`, `cdnVersion` and `contentHash`; the manifest snapshot `GET
/v1/master/{region}/manifests/{contentHash}` names the `gitCommit`:

```bash
git -C <mirror> archive <gitCommit> '*.json' | tar -x -C <case>/expected
```

`content_hash` is that entry's `contentHash`.

**Nuverse payload** (TW/KR/CN). The master blob is a public CDN file:
`<nuverse_master_data_url>/master-data-<cdnVersion>.info`, with `cdnVersion`
from the same history entry. Download it unchanged to
`payloads/nuverse.bin`. Use a `cdnVersion` whose decoded output is the
expected commit: the mirror commit for a data version is the dump of exactly
that blob.

**CP payloads** (JP/EN). The splits need an authenticated game call, so fetch
them through the account node's relay, which returns the untouched encrypted
bytes.

Run both calls against the region's **primary producer node**, the node that
owns the region's account files and runs its master updater, and only for JP
or EN. Never run them on a standby node that receives the accounts through
`account_sync`: a standby must never log in by hand, and a login there
signs in from a second IP with an account the primary is using. Even on the
primary the probe is a real login that rotates the session of an account the
producer uses (its next call logs in again), so do it **once per capture**:

1. `POST /internal/login-probe` with `{"server":"jp"}` (bearer
   `backend.internal_tokens.game_relay` or `backend.internal_token`) returns `suiteMasterSplitPath`. Do it outside a
   SekaiColo or MySekai window.
2. For each path, in order, `POST /internal/game-stream` with
   `{"server":"jp","path":"/<path>"}` and save the body (it must be served as
   `application/octet-stream` with `x-haruki-game-status: 200`; a JSON body is
   an error envelope) as `payloads/split-<n>.bin`.

The splits are only valid for the data version current at that moment, so
take the expected directory from the mirror commit the producer makes for it
(wait for the next `master-updated` if the version is new).

Never commit any of this, never paste payload bytes or keys into an issue, a
pull request or a log.
