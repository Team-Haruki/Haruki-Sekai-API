# Nuverse Schema

Haruki Sekai API restores Nuverse compact msgpack payloads with committed schema assets.

Versioned asset sets live in `Data/structures/6.0.0/` and `Data/structures/6.4.0/`. Each contains the runtime bundle, both AVSC files, and a SHA-256 manifest (`manifest.json`: `gameVersion`, `sourceRegion`, `provenance`, `sha256` per file). The root-level files remain unchanged as legacy 6.0.0 compatibility copies (no manifest). The 6.4.0 set comes from CN iOS metadata and is used by TW, KR and CN.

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

Its version is the `gameVersion` of a `manifest.json` next to it whose
`sha256["nuverse_schema_bundle.json"]` is the file's digest. Without one (the root copy, a
renamed file such as `/runtime/schema.json`) the version is unknown: the bundle works as before,
but staleness is not detected. Copy the set's `manifest.json` next to such a file to get it.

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
3. data version unknown: the app version; neither known: the newest set. Every set newer than
   the data: the oldest one (logged)

At startup the version comes from the version file (`dataVersion`, else `appVersion`). Later,
API responses are restored with the set for the data version the region sends
(`X-Data-Version`; a login moves it first), and a master update is decoded with the set for the
data version it produces. When that version reaches another major.minor the directory is
scanned again, so a set added to a mounted directory is found then; a set that fails to load
keeps the current one (an error log, `haruki_sekai_nuverse_schema_reloads_total{result="failed"}`,
retried after 60 s). A region whose bundle cannot be loaded at startup does not start, as before.

**Stale bundles.** When the loaded bundle's `gameVersion` major.minor is below the data's, the
region logs a warning and `haruki_sekai_nuverse_schema_stale{region}` is 1 (docs/metrics.md).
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

The runtime bundle has an in-repo generator: [`tools/nuverse_schema_generator`](../tools/nuverse_schema_generator) (C#, Mono.Cecil). It reads `Assembly-CSharp.dll` from an Il2Cpp DummyDll dump and writes `Data/structures/nuverse_schema_bundle.json`:

```bash
cd tools/nuverse_schema_generator
dotnet run -- /path/to/DummyDll ../../Data/structures/nuverse_schema_bundle.json
```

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

Regenerate the schemas from the CN DummyDll source, then copy the generated assets back into this repository:

```text
~/Desktop/pjskida/cn/DummyDll
```

Commit all three generated files together:

- `Data/structures/<game-version>/nuverse_schema_bundle.json`
- `Data/structures/<game-version>/master.avsc`
- `Data/structures/<game-version>/suite.avsc`

After updating, run:

```bash
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
