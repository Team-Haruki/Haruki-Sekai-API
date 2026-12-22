# Master table schema: one source, generated artifacts

This repository is the single source of the master table schema. The model
files in `src/models/` plus `tools/schemagen/overrides.yaml` are the source;
`tools/schemagen` generates everything else from them:

| Generated file | Used by |
| --- | --- |
| `schema_info.json` | the ingest (`master_ingest`, the in-sync path, `run_ingest`): table names, column types, unique keys; shipped in the image and the release archives |
| `ent_schemas/generated/<table>.go` | Haruki-Cloud's Ent schemas (copied verbatim, see [Haruki-Cloud](#haruki-cloud)) |
| `docs/migrations/master_tables.sql` | operators: DDL for ingest targets with `create_tables: false` |

Never edit a generated file. CI regenerates all of them and fails on any
difference (job `Schema drift` in `ci.yml`; the tool's own test
`committed_outputs_are_up_to_date` checks the same).

The Nuverse schema bundles (`Data/structures/`, `tools/nuverse_schema_generator`)
are a separate source (the game client's types, see
`docs/nuverse-schema-guide.md`); this generator does not produce them yet.

## Running the generator

```sh
cargo run --manifest-path tools/schemagen/Cargo.toml             # write the files
cargo run --manifest-path tools/schemagen/Cargo.toml -- --check  # compare only (exit 1 on a difference)
```

`--root <dir>` names another checkout. The generator first checks everything
below and writes nothing (exit 2) when a check fails. Writing removes Ent files
of tables that no longer exist. `tools/schemagen` is its own Cargo project (own
lock file, not a workspace member, so the Docker build context stays `src/` and
`crates/`); CI lints and tests it like the workspace.

## Naming rules

- A model file declares `pub type Alias = Vec<AliasElement>;` and the root
  struct. The table is the lowercased alias, pluralized
  (`sekai_schema::naming::pluralize`: kept when it ends in `s`, `+es` after
  `ch`/`sh`/`ss`/`x`/`z`, `y` -> `ies` after a consonant, else `+s`), unless
  `table_names` says otherwise.
- Columns are the fields in snake_case, in declaration order; `id` becomes
  `game_id` (the Ent primary key is `id`); `server_region` is appended.
- Types (`schema_info.json` -> Ent -> PostgreSQL): `i64`/`i32`/`u64`/`u32` ->
  `int64` -> `field.Int64` -> `bigint`; `f64`/`f32` -> `float64` -> `field.Float`
  -> `double precision`; `bool` -> `bool` -> `field.Bool` -> `boolean`;
  `String` and unit-only enums -> `string` -> `field.String` -> `character varying`;
  anything else -> `json.RawMessage` -> `field.JSON` -> `jsonb`. Every column is
  optional (nullable) except `server_region`.
- Unique key: `[[id, server_region]]` for a model with an `id`, none otherwise,
  unless overridden. Ent index names are the lowercased schema type name and the
  columns joined by `_`; a name over 63 bytes becomes its first 30 bytes, `_`,
  and the MD5 of the whole name (what Ent/Atlas does).
- The ingest maps a master file to a table with the same rule, in reverse
  (`sekai_schema::naming::resolve_stem`, used by `MasterSchema`): the stem
  lowercased without `_`, else its `+s`, `+es`, `y`->`ies` forms, against the
  table names and their singulars. One implementation: the table a model is
  generated as is the table its master file is written to. Changing it renames
  tables or rebinds files; the generator's and the ingest's tests fail first.

## `tools/schemagen/overrides.yaml`

Every decision the model files cannot express; the generator refuses anything
inconsistent:

- `file_stems` — real master file stem -> table. Every table has exactly one;
  each stem must be a real file (`src/testdata/master_file_stems.json`) and the
  ingest's resolver must map it to that table. A new model needs its entry.
- `table_names` — model alias -> table, where the plural rule gives the wrong
  name (none today).
- `collisions` — table -> the model file that defines it, when several model
  files produce one table name (none today; without an entry it is an error).
  Two tables that register the same stem key (e.g. `xes` and `xe`) are always
  an error: the ingest could not tell their files apart.
- `tables.<table>.unique_keys` — replaces the default key (DB column names;
  `[]` declares none). Chosen from the real data of all five regions: a key that
  is not unique there fails the ingest of the whole region.
- `tables.<table>.indexes` — non-unique indexes Haruki-Cloud needs (Ent schema
  and DDL only, never `schema_info.json`; `id` there is the Ent primary key).

## The DDL (`docs/migrations/master_tables.sql`)

For targets with `create_tables: false` (the production master database): the
ingest never creates tables there, and a `schema_info.json` table missing from
the database fails the region's run. The file creates every table in the shape
Ent's migration gives it (so a later Ent auto-migrate changes nothing), adds the
columns a table created earlier lacks, creates the missing indexes by Ent name,
and drops the unique indexes the schema no longer declares. It never drops,
renames or retypes a table or a column. Every identifier is quoted, so a column
named after a keyword (`select`, `order`) works.

It is a psql script (`\gexec`, `\if`; psql 10 or later). It first loads the
schema into temporary tables, looks everything up in the catalog and prints the
plan: one row per change, by step (none on an up-to-date database, which it
then leaves untouched without locking any master table). With `dry_run` on it
stops there. `dry_run` is a boolean (`on`/`off`, `1`/`0`, `true`/`false`; off
when not set); any other value stops the script before it does anything.

```sh
psql "$DSN" -X -v dry_run=on -c 'SET ROLE haruki_sekai' -f docs/migrations/master_tables.sql  # plan only
psql "$DSN" -X -c 'SET ROLE haruki_sekai' -f docs/migrations/master_tables.sql
```

Run it outside any transaction (never `-1`/`--single-transaction`: concurrent
index builds refuse to run in one). Every statement is its own transaction, so
no lock outlives its statement:

1. `CREATE TABLE IF NOT EXISTS` for every table (no lock on a table that exists).
2. One `ALTER TABLE … ADD COLUMN` per missing column. It changes only the
   catalog, but under an `ACCESS EXCLUSIVE` lock: while it waits for that lock
   (behind a long query on the table), new readers and writers of the table
   queue behind it. `lock_timeout` (5 s) bounds that wait, then the script
   stops; re-run it. It does not make the wait free: readers of that table can
   stall for up to 5 s.
3. Indexes. On a table that existed before the run, `CREATE INDEX CONCURRENTLY`:
   it never blocks readers or writers, but it waits for every older transaction
   of the database (an ingest run's included), so this step runs without a
   `lock_timeout`. On a table step 1 created, a plain `CREATE INDEX` (empty
   table). An index a failed or cancelled concurrent build left invalid is
   dropped and built again; one that another session is still building
   (`pg_stat_progress_create_index`) is left alone. A unique index whose key
   repeats in the table's rows is not built: a `WARNING` names it (the key in
   `overrides.yaml` does not hold for the data) and the run goes on. The rows
   are checked only once every key column exists: when step 2 has yet to add
   one, the plan says `after step 2 adds its columns` and step 3 checks after
   step 2.
4. `DROP INDEX CONCURRENTLY` of every unique index on a master table whose name
   is exactly the Ent name of its own columns (the same rule as the generated
   names, MD5 shortening included; the script checks the generated names follow
   it), that backs no constraint and is no longer generated, e.g. the old key
   after `unique_keys` changed. A superseded key would refuse rows the current
   key accepts. Every other index (a `create_tables: true` target's
   `<table>_ingest_key`, indexes created by hand, whatever their prefix) is
   never dropped.

An interrupted run is safe to repeat. One run at a time per database: a run
takes a session advisory lock first, and a second run stops at once with an
error while it is held (a dry run takes no lock).

**A new unique index changes the ingest key.** `master_ingest` upserts a table
on its schema key only when a valid unique index with exactly those columns
exists, and deletes and inserts it otherwise; the key is part of the mapping
hash. So when step 3 creates the key's index on a table that has rows and no
valid unique index on the same columns yet (the plan says `a new ingest key`), the next ingest run rewrites that table once, every
region, on that target. That is one table's rows, not a full rewrite, but on a
database where many keys were missing it adds up: read the plan first
(`dry_run`) and apply it outside peak hours. The ingest ignores an index that is
not valid yet (a concurrent build in progress), so it keeps deleting and
inserting until the build is done.

Apply it before deploying a `master_ingest` whose `schema_info.json` adds tables
or columns or changes a key. The dated files next to it are the hand-written
history (a tool test checks they agree with the generated DDL).
### Existing tables on targets with automatic creation

With `create_tables: true`, the ingester creates missing tables using
`ingest::target::typed_table_ddl` (`bigserial`, `text`, index
`<table>_ingest_key`). It leaves existing tables unchanged. Add any new
columns to those tables before the next ingest. For chart levels, run this
on each target that already has `musicdifficulties`.

```sql
ALTER TABLE "musicdifficulties" ADD COLUMN IF NOT EXISTS "is_plus" boolean;
```

Keep the column nullable. Older regions may omit `isPlus`. If ingest already
ran without the column, add it and run ingest again. The live column set
changes the mapping hash, so the file is replayed even at the same data
version. Verify the stored flags against the source before upgrading readers.
See [cutover and rollback](master-registry-storage-and-ingest.md#cutover-and-rollback)
if another writer replaced the rows.

## Engine version and mapping hash

`master_ingest` rewrites a file into a target when the file's sha256 or the
table's **mapping hash** changed (`ingest::target::Target::plan`). The mapping
hash covers the table's `schema_info.json` entry, the target's columns and types,
the key, `raw`, the table's transform tag and `ENGINE_VERSION`. So:

| Change | Rewrites |
| --- | --- |
| a table's `schema_info.json` entry (a column added, a key changed) | that table, every region, every target |
| a target's columns or types for a table (DDL applied) | that table on that target |
| the key's unique index appearing on a target (DDL applied, see above) | that table on that target |
| a table transform (`ingest_engine::table_transform_tag`) | that table, every region, every target |
| `ENGINE_VERSION` | **every table of every region on every target** |

A regeneration that leaves `schema_info.json` byte-identical changes no hash.

`ENGINE_VERSION` is derived: it is the version of the last entry of
`ingest::engine_version::ENGINE_REVISIONS` (today `"1"`, the value it always
had, so nothing is rewritten). A test pins the generic conversion (JSON key ->
column matching, what every column type makes of every JSON value shape:
`ingest_engine::conversion_probe`) to that entry by SHA-256. When a change moves
the probe, the test fails and prints the new digest; the author then decides:

- **Stored rows would differ and must be rewritten** — a deliberate bump: append
  an `EngineRevision` with the next version, the release, what changed and the
  new digest. Changes the probe cannot see (the write SQL, the staging) are
  decided the same way, by hand.
- **Stored rows stay correct** (a refactor, an edge no master file has) — add
  the digest to the last revision's `probes`; nothing is rewritten.

A bump is a full rewrite and must be scheduled with the owner:

1. Every target re-ingests every table of every region on its next run after
   the deploy (startup reconcile). Runs above `stage_tables`/`stage_bytes` are
   staged per file (`staging` status until done): the whole master data set
   (about 417 MB of JSON, see `docs/master-registry-storage-and-ingest.md`)
   written again on every target, with the WAL that produces, which
   replication slots retain.
2. Deploy outside peak hours, one ingest node at a time; watch the WAL slot
   alerts and the disk of the database host; do not deploy a second bump before
   the first has finished everywhere.
3. Rolling the binary back changes the hash back: that is a second full
   rewrite. Prefer fixing forward.

## Adding a model, a column or a table

1. Add or change `src/models/<table>.rs` (`pub type X = Vec<XElement>;`, the
   struct) and `pub mod` in `src/models.rs`. Every file there must define a
   table: the generator refuses one it cannot read as a model.
2. For a new table, add its master file stem to `file_stems` (and keys/indexes
   under `tables` if the default is wrong for the real data). The stem must be
   listed in `src/testdata/master_file_stems.json` (`files`: stem -> the regions
   that have it, from the registry's published master repositories); a stem new
   to the game is added there too, with its regions.
3. Run the generator and commit the model, the overrides, the stem list and
   every generated file together.
4. Apply `docs/migrations/master_tables.sql` to every `create_tables: false`
   target (dry run first). For `create_tables: true`, update
   [existing tables](#existing-tables-on-targets-with-automatic-creation) separately.
   Update Haruki-Cloud's copy of the Ent schemas (below). Deploy `master_ingest`
   and verify the changed tables were rewritten before deploying new readers.

## Haruki-Cloud

Haruki-Cloud reads the master tables through Ent. Its Ent schema for them is a
verbatim copy of `ent_schemas/generated/` (each file starts with
`// Code generated by ent_generator. DO NOT EDIT.`, kept byte for byte when the
generator was consolidated so Cloud's copies did not change). Coordination,
owned by the maintainers of both repositories:

- This repository owns the schema (owner decision 2026-12-17). Cloud never
  edits a copied file; an index or key Cloud needs goes into `overrides.yaml`
  here (`indexes`, `unique_keys`) and comes back through the generator.
- A schema change is one PR here (models, overrides, generated files), then a PR
  in Cloud that copies `ent_schemas/generated/` and regenerates Ent's code. The
  Cloud PR links the commit it copied from.
- Order: the database first (`master_tables.sql`, or Cloud's Ent migration:
  both produce the same shape, so whichever runs second changes nothing), then
  the Cloud release that reads the new columns, then `master_ingest`. Additive
  changes are safe in any order once the tables exist; a Cloud release that
  selects a column the database lacks fails its queries.
- Renaming or removing a table or column is breaking for Cloud and for every
  `create_tables: false` target (the DDL never drops anything): it needs a
  coordinated plan (add the new name, migrate readers, drop the old by hand).
- Open points for the owners: whether Cloud runs Ent auto-migrate against the
  master database or relies on `master_tables.sql`; and whether Cloud's CI
  should fetch `ent_schemas/generated/` from a tagged release of this
  repository instead of a manual copy.
