# Nuverse Schema

Haruki Sekai API restores Nuverse compact msgpack payloads with committed schema assets.

Versioned asset sets live in `Data/structures/6.0.0/`, `Data/structures/6.4.0/` and `Data/structures/6.4.0-r2/`. Each contains the runtime bundle, both AVSC files, and a SHA-256 manifest (`manifest.json`: `gameVersion`, `sourceRegion`, `provenance`, `sha256` per file). The root-level files remain unchanged as legacy 6.0.0 compatibility copies (no manifest; the runtime recognises the bundle as 6.0.0 by its digest). The 6.4.0 set comes from CN iOS metadata and is used by TW, KR and CN. The 6.4.0-r2 set is generated from the same CN iOS 6.4.0 DummyDll with `--suite-master-keys --field-additions` (see [Source Of Truth](#source-of-truth)). Against the 2026-12-18 TW/KR/CN payloads it writes every file 6.4.0 writes byte for byte except two: `billingShopItemRandomBoxGroups` (positional rows, now objects with `id`, `randomBoxGroupId`, `resourceBoxId`, `rate`) and `cardCostume3ds` (each row gains `isInitialObtainHair`, as in JP/EN). Moving a region to it changes those two tables' output, so it is a deliberate rollout.

Runtime files live in [`Data/structures`](../Data/structures):

- `nuverse_schema_bundle.json`: runtime bundle used by [`src/client/nuverse_schema.rs`](../src/client/nuverse_schema.rs)
- `master.avsc`: generated `Sekai.Master*` schemas
- `suite.avsc`: generated `Sekai.SuiteUser` and `Sekai.User*` schemas

## Choosing the bundle

`servers.<region>.nuverse_schema_bundle_path` (TW/KR/CN) accepts a file or a directory.

**A file** is loaded at startup and kept for the life of the process, exactly as before:

```yaml
nuverse_schema_bundle_path: "Data/structures/6.4.0/nuverse_schema_bundle.json"
```

Its version is the `gameVersion` of a `manifest.json` that names the file's SHA-256 in
`sha256["nuverse_schema_bundle.json"]`: the one next to it, else one of a set in the file's own
directory or in `Data/structures` (relative to the working directory, as the default path is;
the image ships it in `/app`). So the root copy (the default path) is 6.0.0, and a renamed copy
such as `/runtime/schema.json` is the version of the committed set it was copied from. When no
manifest names the file the version is unknown: the bundle works as before, but staleness is not
detected. Copy the set's `manifest.json` next to such a file to get it.

**A directory** (or `nuverse_schema_bundles_dir`, which wins over the path when set) holds
bundle sets, one per subdirectory, as `Data/structures/` does:

```yaml
nuverse_schema_bundles_dir: "Data/structures"
```

A subdirectory is a set when it has a `manifest.json` whose `gameVersion` has a numeric
major.minor and a `nuverse_schema_bundle.json`; others are skipped with a warning. The set is
chosen by the major.minor of the region's data version:

1. the set of the same major.minor; with none, the newest older one (stale, see below)
2. among sets of one major.minor: the one whose `sourceRegion` is the region, then the highest
   `gameVersion`, then the last subdirectory name
3. data version unknown: the newest set (never the app version: TW numbers its app 4.2.x
   while data versions and sets follow CN's 6.x). Every set newer than the data: the oldest one
   (logged)

A set whose bundle cannot be loaded (corrupt, truncated) is logged, counted
(`haruki_sekai_nuverse_schema_reloads_total{result="failed"}`) and passed over for the next in
this order, so one broken set does not take the region down; the choice is retried after 60 s
(also when it was made while the data version was unknown). Only when no set can be loaded does
a region fail to start.

At startup the version comes from the version file's `dataVersion`. Later, the region's selection
follows the data version it sends (`X-Data-Version`; a login moves it first): when that reaches
another major.minor the directory is scanned again, so a set added to a mounted directory is
found then. Requests answered while that scan runs wait for it (one scan, never the other
version's bundle). When no set can be loaded the current one stays (an error log,
`result="failed"`, retried after 60 s). An API response is restored with the set for the data
version its request was sent with: one sent before a login moved the region restores with the
set the switch replaced (or one loaded for its version), so a 6.0 body never meets the 6.4
schema. A master update is decoded with the set for the data version it produces, without moving
the region's selection; a second-best choice for that version is reused only until its retry is
due, so a repaired set is picked up. `haruki_sekai_nuverse_schema_stale` judges the region's
selection against the version it sends now, never a response's version.

The startup check (`strict_config`, docs/configuration.md) reports a `nuverse_schema_bundles_dir`
set on JP/EN (ignored there), and one (or a `nuverse_schema_bundle_path` naming a directory) that
cannot be read or holds no set on a region that loads its bundle.

**Switching a region from a file to a directory is not always a no-op.** The directory picks by
the region's data version, so a region whose data is still below the set its file names (KR on
the 6.4.0 file while its data is 6.3.x) gets an older set (6.0.0) and its restored output
changes. Check the region's `dataVersion` major.minor in its version file first.

**Stale bundles.** When the loaded bundle's `gameVersion` major.minor is below the data version
the region sends, the region logs a warning and `haruki_sekai_nuverse_schema_stale{region}` is 1 (docs/metrics.md).
Restoration goes on: records whose int keys moved are mislabelled (6.0→6.4 moved `MasterGacha`
by 3 and `MasterBillingShopItem` by 1) and fields past the old schema are dropped. Add a set
for the new version.

**Unresolved refs.** A bundle that names a type it does not define is logged once when it is
loaded; values of that type pass through unrestored. The committed bundles have six: refs to
nested types written as `Outer/Inner` (for one, `mysekaiFixtures[].gridSize`).

The bundle drives both:

- Nuverse master restore from `master-data-<cdnVersion>.info`
- Nuverse API response restore for mapped profile and ranking fields

## Source Of Truth

The runtime bundle has an in-repo generator: [`tools/nuverse_schema_generator`](../tools/nuverse_schema_generator) (C#, Mono.Cecil, .NET 9). It reads `Assembly-CSharp.dll` from an Il2Cpp DummyDll dump and writes a bundle set: `nuverse_schema_bundle.json` and `manifest.json`. Every path is an argument:

```bash
cd tools/nuverse_schema_generator
dotnet run -- /path/to/DummyDll ../../Data/structures/6.5.0 \
  --game-version 6.5.0 --source-region cn \
  --decisions master_key_decisions.json \
  --provenance "CN iOS 6.5.0 DummyDll, generated 2027-01-10"
```

The output is a set directory (the bundle is written as `nuverse_schema_bundle.json` in it) or
a path ending in `.json` (the bundle itself; `manifest.json` goes next to it). The manifest
records `gameVersion`, `sourceRegion`, `provenance`, the SHA-256 of the bundle and of
`master.avsc` / `suite.avsc` when they are already in the directory (copy them in first, or run
the generator again after), `resolveNestedRefs`, the collisions decided
(`masterKeyCollisions`) and the refs left unresolved (`unresolvedRefs`). Exit codes: 1 an input
is missing, 2 usage, 3 an undecided collision, 4 refs left unresolved with
`--resolve-nested-refs`.

**Master-key collisions.** Several master types can yield the same master key
(`Sekai.ApiData.MasterAdReward` and `Sekai.MasterAdReward` both yield `adRewards`); 22 do in
6.0.0 and 6.4.0. The generator never picks one by itself: every collision needs an entry in
[`master_key_decisions.json`](../tools/nuverse_schema_generator/master_key_decisions.json) with
the type to use and the exact candidate set it was decided for. A collision without one, or
whose candidates changed, stops the generator (exit 3) with the list; decide them in the file
and run it again. `--allow-undecided-collisions` falls back to the old rule (the first full name
in ordinal order) with a warning, for a look at the output only. The committed entries keep
what 6.0.0 and 6.4.0 chose; changing one changes that table's restored output.
[`tools/test_nuverse_bundles.py`](../tools/test_nuverse_bundles.py) checks that the file
reproduces every committed bundle's master map, and that every set's manifest digests match.

**Tables named by `Sekai.SuiteMaster` (`--suite-master-keys`).** The master payload decodes
into `Sekai.SuiteMaster`, whose fields' `[Key("...")]` are the payload's table names. The rule
above derives a key from a type's name, so it misses a table whose type is irregular
(`BillingShopItemRandomBoxGroups` is not named `Master*`). That only matters for a positional
type (int `[Key]`s): its rows arrive as arrays and pass through without field names. Most of
the tables the rule misses use types keyed by name (`MasterBiilingProduct`, the compact tables,
…); their rows arrive as objects that already carry their names, and a schema would only reorder
the fields and rename a compact table's `__ENUM__`. With `--suite-master-keys` the generator adds
each SuiteMaster key the rule does not yield **whose element type is positional**, with that
type's schema; a key the rule yields keeps its type. When SuiteMaster declares a different type
for such a key the generator prints a warning and keeps the rule's type: in CN 6.4.0 six keys
(`adRewards`, `subGameCharacters`, …) use the `Sekai.ApiData` twin of the client's type, with the
same fields except `MasterAreaSpiritWorldTreeReactionLottery.weight` (`int` vs the client's
`float`). The added keys are listed in the manifest as `suiteMasterKeys`, and
`tools/test_nuverse_bundles.py` reproduces them.

**Fields newer than the DLL (`--field-additions`).** A server newer than the client the DLL
comes from can append positions to a record; without a field for them the values are dropped
("more array positions than its schema"). [`field_additions.json`](../tools/nuverse_schema_generator/field_additions.json)
names such positions (record, `msgpack_key`, name, type and a `source` saying where the name comes
from, usually the same table in a CP region, whose payload is keyed by name). The generator
appends them to the record and lists them in the manifest as `fieldAdditions`; it stops when the
DLL already declares the position or name, so drop an entry once a newer DLL has it.

The service warns once per table about a master table with positional rows and no schema, and
once per record about dropped positions. Neither flag is on by default, so the committed 6.0.0
and 6.4.0 bundles (`nuverse_schema_bundle.json`) regenerate byte for byte; the regenerated
manifest also records generator settings (`resolveNestedRefs`, collisions, unresolved refs) that
the older committed manifests predate.

**Nested-type refs.** A field typed by a nested class (`MasterMysekaiFixture.MasterGridSize`,
`UserGamedata.PaidUnitPrice`, four more) has always been written as a ref to `Outer/Inner`,
while its record is defined as `<namespace>.Inner`: the ref never resolves and those values
pass through as raw arrays (`mysekaiFixtures[].gridSize`, for one). The generator lists every
unresolved ref, and so does the service when it loads a bundle. By default it keeps writing
them the old way, so regenerating does not change these values. `--resolve-nested-refs`
defines a nested record under its declaring type (`Sekai.ApiData.MasterMysekaiFixture.MasterGridSize`)
and refers to it by that name, so the values are restored into objects: a change to master
output (and to what Haruki-Cloud and the ingest targets receive) to roll out deliberately, as a
new bundle set.

AVSC format details and Go/Python/Rust consumption examples are maintained in StructTool:

[Team-Haruki/Haruki-Nuverse-StructTool](https://github.com/Team-Haruki/Haruki-Nuverse-StructTool)

Use StructTool `main` for the AVSC generator and parser examples. Besides the Rust restore integration, this repository keeps the generated runtime assets and the bundle generator above.

## Field Naming

Haruki's committed schemas use JSON output field names, not raw C# member names. During generation, field names are normalized to camelCase and leading backing underscores are removed while `msgpack_key` preserves the original compact-msgpack key.

Examples:

- `Id` with `msgpack_key: 0` becomes field name `id`
- `ExchangeCategory` with `msgpack_key: 2` becomes field name `exchangeCategory`
- `_assetbundleName` with `msgpack_key: 11` becomes field name `assetbundleName`

Do not replace these assets with raw exporter output unless the same normalization has been applied, or restored JSON can contain PascalCase keys or duplicate PascalCase/camelCase fields.

## Nuverse 6.4 login compatibility

CN and TW 6.4 return account/session information from `POST /api/user/auth`;
master versions come from `POST /api/user/{userId}/login`. The master updater
and internal login probe fetch that metadata when a Nuverse auth response lacks
data, asset, or CDN versions. Complete legacy responses and CP logins keep their
existing flow. This also covers KR's planned 6.4 upgrade without switching its
live credentials before the rollout.

On 2026-09-22, TW 6.4 login was verified with the CN 6.4 AES key/IV and appHash,
`appVersion: 6.4.0`, and the `device_id` request header from the CN configuration.
Without that header, auth returned an encrypted `403 session_error`. Keep these
values in the private deployment configuration. Revalidate them against KR after
its upgrade; sharing the protocol does not establish that its credentials match.

TW CDN 274 (data 6.4.0.2) still used its pre-6.4 AES key/IV, so it required
`master_aes_key_hex` and `master_aes_iv_hex` separately from the new API cipher.
Later on 2026-09-22, CDN 275 (data 6.4.0.3) switched to the new API cipher;
clear both master overrides for that payload. Both override fields must be set
together; leaving both empty uses the API cipher. Verify the CDN cipher separately
during KR's upgrade, even if its API accepts the same identity as CN/TW.

Keep region-specific bundles in separate directories when regions upgrade at
different times (set `sourceRegion` so a region prefers its own). CN 6.4 assets are in
`Data/structures/6.4.0/`. Changing a region's configured path or directory requires restarting
the account service; with a directory, a version move picks the matching set without one.

## Updating Assets

For a new client version, write a new set; never regenerate a committed set in place (its
bytes decide the master output of every region that loads it). A new set from the same client
(different generator options) is named `<game-version>-r<N>` with the same `gameVersion`; in a
bundles directory the later name wins within that major.minor.

`.gitignore` only re-includes the listed set directories: add `!Data/structures/<set>/` and
`!Data/structures/<set>/**` for a new set, or `git add` will skip it.

1. Generate `master.avsc` and `suite.avsc` from the DummyDll with StructTool into
   `Data/structures/<game-version>/`
2. Run the generator above into the same directory with `--game-version <game-version>`
   (it writes the bundle and a manifest with all three digests)
3. Resolve any collision it reports in `master_key_decisions.json`
4. Run `python3 -m unittest discover -s tools -p "test_*.py"` and the Rust checks below

Commit the four files together:

- `Data/structures/<game-version>/nuverse_schema_bundle.json`
- `Data/structures/<game-version>/master.avsc`
- `Data/structures/<game-version>/suite.avsc`
- `Data/structures/<game-version>/manifest.json`

A region on a bundles directory picks the new set up when its data reaches that major.minor; a
region on a file path needs its path changed (and a restart).

After updating, run:

```bash
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
