# Compact catalog exports

For JP and EN the master syncer writes smaller variants of the largest catalogs next to
the originals:

| Original | Compact file | Encoding |
|---|---|---|
| `cards.json` | `compactCards.json` | rows, with `cardParameters` as columns |
| `gachas.json` | `compactGachas.json` | rows, with `gachaDetails` as columns |
| `costume3ds.json` | `compactCostume3ds.json` | the whole table as columns |

The originals retain their bytes and schema. Both variants are listed in the registry
manifest, published as immutable blobs, and included in the git mirror. The compact files
are JSON without indentation.

TW, KR and CN have no exports. `compact*` files there come from the game itself and carry
only `__ENUM__` (see [Columns](#columns)); the producer derives the row tables from them.

## Columns

Column objects follow the Nuverse `__ENUM__` convention. Each ordinary property is an
equal-length array; row `i` consists of the value at index `i` in every column. `__ENUM__`
maps dictionary-encoded column names to their value arrays: the column's integers are
zero-based indices into that dictionary, whose entries are in order of first appearance.
Dictionary encoding is used only when it saves bytes, with one exception
[below](#whole-tables). An empty `__ENUM__` is retained as an encoding marker, so readers
can distinguish generated columns from unmodified native objects.

## Nested fields

`compactCards` and `compactGachas` remain arrays of catalog records. Only `cardParameters`
in cards and `gachaDetails` in gachas are transformed: a nonempty array of objects with
identical field sets becomes a column object when that is smaller. All fields, IDs, row
order, nulls, booleans, numbers and strings are retained. Heterogeneous rows, empty arrays
and native object values are preserved as-is. A null cell is a null. For example:

```json
{"id":[1,2],"cardId":[2,3],"weight":[1,1],"isWish":[false,false],"__ENUM__":{}}
```

## Whole tables

`compactCostume3ds` is a single column object for the whole table. Its rows do not all have
the same keys, so a third kind of property, `__OPTIONAL__`, says what a null cell means:

- `__OPTIONAL__` maps the name of every column that some row has no key for to `true`. It is
  left out when there is no such column.
- A null cell of a column listed there is an **absent key**: the row does not have it.
- A null cell of any other column is a null.
- A column with both absent keys and nulls is always dictionary-encoded, and the null is an
  entry of its dictionary. So its null cells are the absent keys, and an index that leads to
  `null` is a null.

`__ENUM__` comes first and is always there, then `__OPTIONAL__`, then the columns in the
order in which the table first mentions them. The order of the keys within a row is not
retained; everything else is. The table

<!-- The next two blocks are checked by updater::compact::tests. -->
```json
[
  {"id": 1, "kind": "default", "name": "A"},
  {"id": 2, "kind": "default", "name": null},
  {"id": 3, "kind": "default", "name": "A"},
  {"id": 4, "kind": "default", "name": "B", "obtain": "shop"},
  {"id": 5, "kind": "default"}
]
```

becomes

```json
{"__ENUM__":{"kind":["default"],"name":["A",null,"B"]},"__OPTIONAL__":{"name":true,"obtain":true},"id":[1,2,3,4,5],"kind":[0,0,0,0,0],"name":[0,1,0,2,null],"obtain":[null,null,null,"shop",null]}
```

Row 2 has a null name and row 5 has none; `obtain` exists in row 4 only.

A table that columns cannot stand for is not exported: an empty table, one whose rows have
no keys at all, one with a row that is not an object or that has a key named `__ENUM__` or
`__OPTIONAL__`, and one whose columns would take more than 64 MB of memory (JP `costume3ds`,
130,000 rows, needs about 35 MB).

## Reading them

Consumers should select the compact file only when the current manifest lists it, expand the
columns before caching under the logical `cards`/`gachas`/`costume3ds` name, and fall back to
the original file from that manifest if fetching or decoding fails. Reject uneven columns or
invalid dictionary indices rather than silently dropping rows. The rules above also decode
the game's own `compact*` tables: those have no `__OPTIONAL__`, so every null cell is a null,
as in the row tables the producer derives from them.

## Generation

Exports are generated before pruning and git publication on a JP or EN bundle sync. An
unchanged-version poll also backfills missing exports, so deployment does not require a new
game version. Source mtimes are preserved for byte-identical bundle members; an export at
least as new as its source is reused. Generation streams one record at a time (the
whole-table writer keeps each column's distinct values and one index per cell) and atomically
renames a temporary file. A failed rebuild, a table that cannot be represented included,
removes the stale target so it cannot be advertised alongside newer source data;
synchronization continues with the original file and later polls retry the optional export.
Failure to remove a stale target still aborts the sync.

A bundle that ships one of these names itself wins: its file is published as it came, and no
export is written over it.

An existing export is judged by its mtime alone, not by the version of the encoder that wrote
it. A release that changes an encoding must therefore use another file name, or have the old
exports deleted from the master directory so the next poll writes them again.

An older release that does not know an export prunes it with the next bundle sync, before
publishing. It stays next to newer originals when pruning is off (`prune_stale: false`) or a
guard keeps the file (`prune_max_files`, `prune_min_ratio`, `prune_protect`): after such a
rollback, check that the exports are gone and delete them by hand if not.

### Memory of the git push

The exports are more large files in the mirror, and git's delta search holds several of them
at once. The same search runs in the maintenance git starts by itself after a fetch. Largest
git process for one real EN update, with the image's git, two CPUs and a limit of 768 MB:

| | git's defaults | with the settings below |
|---|---|---|
| push without the exports | 708 MB | 231 MB |
| push with the exports | 749 MB | 251 MB |
| maintenance after a fetch | killed at the limit | 209 MB |

Maintenance that is killed leaves the objects loose, and the next fetch tries again. On a node
with a memory limit, set these in the worktree of each region that has exports (git reads them
on every run, no restart needed):

```sh
git config pack.threads 1
git config pack.windowMemory 32m
git config pack.deltaCacheSize 16m
```

## Checking real data

For an offline round-trip check against local source files of one region (also writes the
exports into that fixture directory):

```sh
HARUKI_TEST_COMPACT_MASTER_DIR=/path/to/fixtures \
  cargo test --lib real_catalog_round_trip -- --ignored --nocapture
```
