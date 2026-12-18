# geosquare_v2 DuckDB extension

A loadable DuckDB extension for the GeoSquare V2 grid (spec 2.0). It wraps the Rust core in
`core/` through the DuckDB C extension API, so **one binary loads in DuckDB 1.4 to 2.0**
(tested on 1.4.0, 1.4.5, 1.5.0, 1.5.6 and 2.0.0). The same code builds for the three
DuckDB-Wasm bundles (`wasm_eh`, `wasm_mvp`, `wasm_threads`) for use in the browser.

SQL names follow `geosquare-v2` and the engine bindings. It is not related to the V1
extension `geosquare_grid_duckdb`.

## Install

Published repository (public, CORS enabled) with builds for every DuckDB release from 1.4.0
to 2.0.1: `linux_amd64` and `linux_arm64` (glibc 2.28+), `windows_amd64`, `osx_amd64` and
`osx_arm64` (macOS 11+), and for DuckDB-Wasm `wasm_eh`, `wasm_mvp` and `wasm_threads`.
DuckDB 1.4.5 (Python wheel) fails to install any extension from an `https://` repository,
DuckDB's own included; use the same URL with `http://` there:

```sql
SET allow_unsigned_extensions = true;   -- the build is not signed by DuckDB
INSTALL geosquare_v2 FROM 'https://geosquare-static.s3.ap-southeast-3.amazonaws.com/geosquare-v2';
LOAD geosquare_v2;
```

DuckDB-Wasm: open the database with `allowUnsignedExtensions: true`, then the same `INSTALL`
and `LOAD` (or `GeosquareCellsWasm.open({ extension: '<that url>' })` from `examples/`).

DuckDB 1.4.5 cannot `INSTALL` from any `https://` repository: a regression in that release, it
also fails for `https://extensions.duckdb.org` and `https://community-extensions.duckdb.org`, and
makes no network request at all (1.4.4 and 1.5.0 work). Its default repositories use plain
`http://`, which still works, and so does `INSTALL geosquare_v2 FROM 'http://geosquare-static.s3.ap-southeast-3.amazonaws.com/geosquare-v2'`
(but this build is unsigned, so plain HTTP can be tampered with on the way). Safer on 1.4.5:
download over HTTPS and load the file, or upgrade DuckDB:

```sh
curl -sO https://geosquare-static.s3.ap-southeast-3.amazonaws.com/geosquare-v2/v1.4.5/linux_amd64/geosquare_v2.duckdb_extension.gz
gunzip geosquare_v2.duckdb_extension.gz   # then: INSTALL './geosquare_v2.duckdb_extension'; LOAD geosquare_v2;
```

The repository has Linux (amd64, arm64), Windows (amd64), macOS 11+ (amd64, arm64) and
DuckDB-Wasm builds; `scripts/publish_local.sh` builds all of them on one Linux machine and
republishes. Other repositories: see `community/README.md`.

## Build and load

```zsh
cd bindings/duckdb
./build.sh            # -> build/linux_amd64/geosquare_v2.duckdb_extension
```

```sql
-- unsigned local build
SET allow_unsigned_extensions = true;   -- or start DuckDB with -unsigned
LOAD 'build/linux_amd64/geosquare_v2.duckdb_extension';
SELECT geosquare_engine_version();
```

`DUCKDB_PLATFORM` sets the platform written into the extension footer (default
`linux_amd64`); `CARGO_BUILD_TARGET` cross-compiles.

## DuckDB-Wasm (browser)

```zsh
source <emsdk>/emsdk_env.sh      # Emscripten 6.0.9, as in DuckDB's extension CI
rustup toolchain install nightly --component rust-src --target wasm32-unknown-emscripten
PLATFORM=all ./build_wasm.sh     # -> build/{wasm_eh,wasm_mvp,wasm_threads}/geosquare_v2.duckdb_extension.wasm
```

One build per DuckDB-Wasm bundle; DuckDB picks the file of its bundle's platform
(`PRAGMA platform`):

| DuckDB-Wasm bundle | platform | notes |
|---|---|---|
| `eh` (1.4/1.5 packages), `base` (2.0) | `wasm_eh` | current browsers |
| `mvp` (1.4/1.5 packages) | `wasm_mvp` | browsers without Wasm exception handling |
| `coi` (1.4/1.5), `threads` (2.0) | `wasm_threads` | cross-origin isolated pages (COOP/COEP) |

Rust std is rebuilt with `panic=abort` (no unwinding imports, so the module also links into
the `mvp` bundle), and with atomics for `wasm_threads` (shared memory); local files and
threads are left out of every Wasm build (the browser reads over HTTP). In the threads
bundles DuckDB's own `parquet` extension currently fails to load from extensions.duckdb.org
(it is not built with shared memory), so datasets cannot be read there yet; the grid
functions work.

```js
const db = new duckdb.AsyncDuckDB(logger, worker);   // @duckdb/duckdb-wasm, "base" bundle
await db.instantiate(bundle.mainModule);
await db.open({ allowUnsignedExtensions: true });
const c = await db.connect();
await c.query("LOAD 'https://<host>/geosquare_v2.duckdb_extension.wasm'");
await c.query("SELECT count(*) FROM query_cell_dataset('https://<host>/population', bbox := [106.8, -6.3, 106.9, -6.2])");
```

Tested in headless Chromium (`tests/wasm/run.sh`) with DuckDB-Wasm `1.33.1-dev118.0`
(DuckDB v2.0.0: `base`, `threads`) and `1.32.0` (DuckDB v1.4.3: `mvp`, `eh`, `coi`): grid
functions, polyfill, roll-ups, radius, several datasets, and flat, partitioned and Iceberg
datasets over HTTP give the same results as native DuckDB (datasets: not in the threads
bundles, see above).
Over plain HTTP, folders cannot be listed, so the reader uses `manifest.json`,
`data/part-00000.parquet`, the partition index `gid_prefixes.json` (written by
`write_cell_dataset`) and `metadata/version-hint.text`. Iceberg tables are scanned with
`allow_moved_paths`, so a table written locally can be served from another location.
Writing is meant for the backend.

## Grid functions

| Function | Returns |
|---|---|
| `point_to_cell(domain_code, longitude, latitude, level [, allow_candidate_crs])` | `STRUCT(domain_code, level, x_idx, y_idx, gid, uri, packed_id)` |
| `pack(domain, gid)` (domain = code or id) | `BIGINT` packed id |
| `pack_int64(domain_id, level, x_idx, y_idx)` | `BIGINT` |
| `unpack_int64(packed_id)` | `STRUCT(domain_id, level, x_idx, y_idx)` |
| `canonical_to_gid(level, x_idx, y_idx)` | `VARCHAR` |
| `gid_to_canonical(domain_code, gid)` | `STRUCT(domain_code, level, x_idx, y_idx)` |
| `parent(gid)` / `children(gid)` | `VARCHAR` / `VARCHAR[]` |
| `k_ring(gid, k)` / `k_disk(gid, k)` | `VARCHAR[]` |
| `distance_m(gid_a, gid_b)` / `cell_distance(uri_a, uri_b)` | `DOUBLE` metres |
| `cell_side_m(level)` | `DOUBLE` |
| `descendant_range(domain, parent_gid, child_level)` | `STRUCT(lo, hi)` packed range (spec 8.1) |
| `parse_uri(uri)` | `STRUCT(domain_code, gid)` |
| `cell_to_geometry(domain_code, gid [, output_crs [, format [, allow_candidate_crs]]])`, `cell_to_geometry(packed_id, ...)` (domain from packed id) | WKT or GeoJSON; `output_crs` `'grid'` (default, as in v2) or `'EPSG:4326'` |
| `verify_registry(database_path, signature_path, trust_path)` | `BOOLEAN`; verifies the database digest, Ed25519 signature, and trusted key |
| `polygon_to_cells(domain_code, wkt, level, ...)` | table: `domain_code, level, x_idx, y_idx, gid, uri, packed_id, coverage_ratio` |
| `polyfill(domain_code, wkt, level, ...)` | table: `gid, coverage_ratio` |
| `line_to_cells(domain_code, wkt, level, source_crs := ..., max_candidate_limit := ...)` | table: same cell columns + `length_ratio` (share of the whole line inside the cell, as in v2) |
| `packed_to_gid(packed_id)` | `VARCHAR` gid of a packed id |
| `detect_table(query, domain_code := ..., level := ..., max_rows := 100000)` | table: `column, kind, status, reason, valid_ratio, domain_codes, domain_ids, levels, invalid_examples` (spec 2.0 section 14; x_idx/y_idx as one pair; `max_rows` rows are read, 0 = all) |
| `v1_gid_to_cell(domain_code, gid_v1, level)` | the v2 cell holding the centre of a GeoSquare v1 cell, same `STRUCT` as `point_to_cell` |
| `v1_gid_center(gid_v1)` / `v1_gid_to_geometry(gid_v1 [, format])` | `STRUCT(lon, lat)` / the v1 cell box in lon/lat as WKT or GeoJSON |
| `lonlat_to_v1_gid(longitude, latitude, level_v1)` | `VARCHAR` v1 gid (v1 level 12 = 50 m, 9 = 1 km), identical to `@geosquare/grid` `lonLatToGid` |

The six released domains are `BN`, `ID`, `LA`, `MY`, `PH`, and `SG`. `point_to_cell` and WGS84 `cell_to_geometry` reject candidate domains by default. Pass `true` as the final `allow_candidate_crs` argument for technical candidate use. The candidate domains are `KH`, `MM`, `TH`, `TL`, and `VN`.

### Candidate CRS use

This call is blocked because `VN` is a candidate domain:

```sql
SELECT point_to_cell('VN', 107.868144, 15.981051, 5);
```

Use the final boolean only for technical work:

```sql
SELECT point_to_cell('VN', 107.868144, 15.981051, 5, true);
SELECT cell_to_geometry('VN', 'H3T4T', 'EPSG:4326', 'wkt', true);
```

The final `true` does not make the domain production-ready. It only enables explicit candidate use. The same rule applies to WGS84 cell geometry.

`polygon_to_cells` / `polyfill` take `source_crs := 'EPSG:4326' | 'grid'`,
`coverage_mode := 'GRID_PLANAR' | 'EQUAL_AREA'`, `min_coverage := 0.0`,
`max_candidate_limit := 100000`, and `allow_candidate_crs := false`.
Candidate domains reject WGS84 input by default. Pass `allow_candidate_crs := true` only for
technical candidate use:

```sql
SELECT * FROM polyfill(
  'VN',
  'POLYGON ((107.8 15.9, 107.9 15.9, 107.9 16.0, 107.8 16.0, 107.8 15.9))',
  12,
  allow_candidate_crs := true
);
```

These functions follow `geosquare_v2.polyfill_stream`: vertices are
projected without densification, the intersection is taken in the grid plane, cells come in
row-major order, and a cell is kept when `ratio > 0 and ratio >= min_coverage`.
`EQUAL_AREA` measures both areas in Equal Earth (EPSG:8857), the profiles' equal-area CRS.
Invalid polygons (self-intersections, holes outside the shell, overlapping parts) are
repaired like `shapely.make_valid` (even-odd over all rings); valid input is untouched.

### Names compared with the Python and Wasm bindings

Every function of `bindings/python` (`geosquare_engine`) and `bindings/wasm` is here. Three
have another name in SQL because the binding name is taken by DuckDB, and one returns a
different shape:

| Python / Wasm | DuckDB | Why |
|---|---|---|
| `encode(level, x_idx, y_idx)` | `canonical_to_gid(level, x_idx, y_idx)` | `encode` is DuckDB's BLOB function |
| `decode(gid)` | `gid_to_canonical(domain_code, gid)` | `decode` is DuckDB's BLOB function (DuckDB 1.4 resolves `decode('<gid>')` to it) |
| `unpack(packed)` → `(domain_id, gid)` | `packed_to_gid(packed_id)` → gid, `unpack_int64(packed_id)` → `(domain_id, level, x_idx, y_idx)` | `UNPACK(...)` is DuckDB syntax |
| `version()` (Wasm), `__version__` (Python) | `geosquare_engine_version()` | a plain `version()` is DuckDB's own |
| `detectTable` (Wasm), `detect_table` (Python) | `detect_table(query, ...)` | takes a query instead of a dict of columns; dtype comes from the column type (VARCHAR → string, integers → int64, others → other) |

Same names: `pack`, `parent`, `children`, `descendant_range`, `k_ring`, `k_disk`,
`distance_m`, `cell_side_m`. Only in DuckDB: `point_to_cell`, `pack_int64`, `cell_distance`,
`parse_uri`, `cell_to_geometry`, `polygon_to_cells`, `polyfill`, `line_to_cells` and the dataset
functions.

Not registered: the engine names `encode`, `decode` and `unpack`. `encode`/`decode` are DuckDB
BLOB built-ins (DuckDB 1.4 resolves `decode('<gid>')` to the built-in) and `UNPACK(...)` is
DuckDB syntax. Use `canonical_to_gid`, `gid_to_canonical` and `unpack_int64`.

### Registry verification

Verify the signed registry before using its profiles:

```sql
SELECT verify_registry(
  '/path/registry.db',
  '/path/registry.db.sig',
  '/path/registry-trust.json'
);
```

The function raises an error for a changed database, bad signature, or untrusted key.
It returns `true` only after all three checks pass.

## Cell datasets: flat, partitioned, Iceberg

Worked examples for all three layouts (polygon, bbox, line and point queries, roll-ups,
joins, writes, snapshots, S3/HTTP, choosing a partition level):
[docs/query-examples.md](docs/query-examples.md). Every example there is run by
`tests/test_docs_examples.py`.
Creating and changing datasets (create, insert, update/upsert, delete, schema and partition
changes, for every layout): [docs/write-guide.md](docs/write-guide.md).
Time cubes (`cell_time_values`, one row per cell and period: `period_type` year, quarter,
month, week, day or hour, `period`, `period_from` / `period_to`, `time_rollup`, file pruning by
period; a read without a period returns the cube's `default_period`, else the latest period,
`period := 'all'` the whole cube; opt-in `period_bounds` columns and vintages with as-of reads):
[docs/time-cube.md](docs/time-cube.md).
Compact cell sets (`cell_compact_set`), CATEGORICAL `majority_weighted` roll-ups, features to
cells by value semantics, operational country boundaries, Crosswalk 1.0, time values from any
query and manifest 1.1 compact extents: [docs/sets-boundaries-crosswalks.md](docs/sets-boundaries-crosswalks.md)
(checked against the Python reference by `tests/test_parity_oracles.py`).
Ready-to-use wrappers for Node (`@duckdb/node-api`), the browser (DuckDB-Wasm) and Python,
with one API (`summarize`, `cells`, `rollup`, `atPoints`, `featureCollection`, `stream`,
`write`): [examples/](examples/README.md).

These follow the geosquare-v2 cell dataset contract (`manifest.json`, the manifest embedded
in every Parquet file under `geosquare.manifest` unless an Iceberg table opts out with
`embed_manifest := false`, files sorted by `packed_id`).

| Layout | Files |
|---|---|
| `flat` | `<path>/manifest.json`, `<path>/data/part-00000.parquet` |
| `partitioned` | `<path>/manifest.json`, `<path>/data/gid_prefix=<L>/part-00000.parquet` (spec 2.0 section 15) |
| `iceberg` | Iceberg format v2 table at `<path>`, partitioned by `truncate(W, packed_id)`; cell manifest in the table property `geosquare.manifest` |

```sql
-- write: the query needs packed_id or gid; missing identity columns are derived
SELECT * FROM write_cell_dataset(
  'SELECT packed_id, population FROM read_parquet(''src/*.parquet'')',
  '/data/population', layout := 'partitioned', partition_level := 5,
  value_semantics := 'COUNT', aggregation_rule := 'sum');

-- read the whole dataset (layout detected; Iceberg uses the newest metadata)
SELECT count(*) FROM read_cell_dataset('/data/population');

-- area query: polygon, line or point WKT (lon/lat) or bbox. Adds coverage_ratio (polygon,
-- bbox), length_ratio (LINESTRING/MULTILINESTRING) or point_count (POINT/MULTIPOINT)
SELECT sum(population * coverage_ratio)
FROM query_cell_dataset('/data/population', geometry := 'POLYGON ((...))', min_coverage := 0.0);
SELECT * FROM query_cell_dataset('s3://bucket/population', bbox := [106.8, -6.3, 106.9, -6.2]);
```

`write_cell_dataset(query, path, ...)` options: `layout`, `mode := 'create' | 'overwrite' |
'append'` (append is Iceberg only), `domain_code`, `level`, `partition_level` (new dataset: 5,
100 km; datasets of level 5 or coarser: `level - 1`; an existing dataset keeps its own), `row_group_size` (new dataset: 131,072; an existing dataset keeps its
stored value, 8192 if written before 0.4.0), `page_index` (default false; DuckDB 2.0.1+), `identity := 'query' | 'compact'`, `value_semantics`,
`aggregation_rule`, `value_fields` / `coverage` / `source` (JSON text overriding those
manifest sections) and `notes`. `value_semantics` / `aggregation_rule` take one word for all
numeric columns or a JSON object per column, e.g. `'{"population": "COUNT", "score":
"MEASUREMENT"}'`. Value columns keep their own names and types; any number of them.
Before writing it checks one domain, one level, unique cells, and that gid, packed_id, x_idx
and y_idx agree; an Iceberg append also refuses cells already in the table.

Descriptive metadata, at write time or later with `update_cell_metadata(path, ...)` (no data
rewrite; Iceberg gets a new metadata file with the same snapshot):

- `units` — text for every value column, or `'{"people_*": "people", "hazard_eq": "index 0-1"}'`
  (`*` patterns; exact names win) → `value_fields[].unit` of the cell manifest
- `source := '{"source_dataset": ..., "source_crs": ..., "source_row_count": ..., "format": ...}'`
  and `coverage := '{"assignment_method": ..., "boundary_policy": ..., ...}'` — merged into the
  manifest sections; keys outside the geosquare-v2 contract are refused
- `title`, `description`, `data_period`, `data_version`, `column_descriptions` (same form as
  `units`) — not in the v2 contract, so kept in `dataset_info` (Iceberg table property
  `geosquare.dataset_info` and each column's schema `doc`; `dataset_info.json` for flat and
  partitioned); `notes` → `provenance.notes`

Read it back with `cell_dataset_info(path)` (one row: title, description, period, version,
source, coverage, provenance, manifest) and `cell_dataset_columns(path)` (one row per value
column: type, semantics, aggregation rule, unit, description).

Numeric value columns are written with 0 in place of NULL (`fill_nulls`, default `true`;
the column type is kept, text columns are left alone). Pass `fill_nulls := false` when NULL
means "not measured" and must stay distinct from 0.

Iceberg manifests are written with the Avro `deflate` codec, one manifest per 128 data
files (in packed_id order) with each manifest's partition range in the manifest list.

Reading an Iceberg table with `query_cell_dataset`: the table is found through
`metadata/version-hint.text` (no listing), the manifest list and only the manifests whose
partition range covers the query are read once per process and cached (Iceberg metadata
files are never rewritten), the data files are picked from the query cells' partition
values or packed_id bounds, and read with `read_parquet`. Tables with delete files or
nested column types fall back to `iceberg_scan`. `read_cell_dataset` (whole table) uses
`iceberg_scan`. `column_metrics` sets which
columns get per-file counts and lower/upper bounds in the manifest: `'auto'` (default,
Iceberg's rule: the first 100 columns plus the cell id columns), `'key'` (gid, packed_id,
x_idx, y_idx only; use it for wide tables, where bounds on hundreds of value columns make
every manifest, and so every query plan, large) or `'all'`.

For an `s3://` target DuckDB writes the data files to a local staging folder and the
extension uploads them in parallel (`GEOSQUARE_V2_UPLOAD_CONCURRENCY`, default 32), since
one remote COPY per partition is slow with thousands of partitions. The folder is
`$GEOSQUARE_V2_STAGING_DIR` or the system temp folder, needs room for the written data,
and is removed afterwards. Metadata is written only after every data file is uploaded.

Partitions are written in parallel on the internal connections (`GEOSQUARE_V2_WRITE_THREADS`,
default 8; 1 in DuckDB-Wasm). The staged rows live in an in-memory database attached as
`gs_stage_mem` for the duration of a write, so every connection can read them.

Modes: `create` refuses an existing target; `append` adds an Iceberg snapshot;
`overwrite` replaces a flat/partitioned folder (old objects deleted) or writes an Iceberg
`overwrite` snapshot holding only the new rows. An Iceberg overwrite may add or drop
columns (new schema id, unchanged columns keep their field ids) and change
`partition_level` (new partition spec); older snapshots stay readable by metadata path.

### Writing to S3

Every layout writes straight to `s3://bucket/prefix`. Parquet goes through DuckDB `COPY`, so
DuckDB needs an S3 secret (`CREATE SECRET (TYPE s3, PROVIDER credential_chain)` or with
keys). The Iceberg metadata, manifest reads and `overwrite` deletes use the extension's
native S3 client, which takes endpoint, region, URL style and SSL from that same DuckDB
secret (DuckDB never reveals the secret key) and the keys from, in order: `s3_access_key_id`
/ `s3_secret_access_key` / `s3_session_token` parameters, `AWS_ACCESS_KEY_ID` /
`AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`, the `~/.aws/credentials` profile
(`AWS_PROFILE`), then container/instance/web-identity credentials. `s3_region`,
`s3_endpoint`, `s3_url_style` and `s3_use_ssl` override the secret. Tested against an S3
emulator (`tests/test_s3.py`); pyiceberg reads the result.

Lines follow `geosquare_v2.line_to_cells` (identical on test lines); a segment lying exactly on
an internal cell edge goes to the cell on its high side (spec 2.0 half-open rule), so the
ratios of a line always sum to 1, whereas the Shapely oracle can count such a segment twice.

`radius_m` with a `POINT` queries a circle (true distance); `with_geometry := 'wkb'` and
`cell_to_wkb(...)` give WKB outlines for DuckDB spatial (vector tiles: see docs).

`snapshot_id := <id>` / `as_of := <timestamp>` / `snapshot_tag := '<tag>'` on `read_cell_dataset`,
`query_cell_dataset` and `query_cell_datasets` read an older Iceberg snapshot.
`tag_cell_dataset(path, tag := ..., snapshot_id := <current>)`, `untag_cell_dataset(path, tag :=
...)` and `cell_dataset_snapshots(path)` manage standard Iceberg tags (see
[docs/write-guide.md](docs/write-guide.md#snapshot-tags-iceberg)).

Remote reads stream through an internal connection with a 256 MB read-ahead buffer
(`GEOSQUARE_V2_STREAM_BUFFER`, e.g. `1GB`); DuckDB's ~1 MB default made S3 scans nearly
sequential.

`alter_cell_dataset(path, rename_columns := ..., drop_columns := ..., add_columns := ...)` changes
an Iceberg table's columns without rewriting data. `list_cell_datasets(prefix)`,
`validate_cell_dataset(path)` and `cell_dataset_stats(path [, exact := true])` inspect datasets;
`mode := 'upsert'` rewrites only the partitions an update touches.

`read_raster(path, bbox := [...])` streams the pixels of a GeoTIFF/COG (local or S3, range reads)
for raster-to-cell conversion in SQL. Only pixel centres inside `bbox` are returned.

`compact_cell_dataset(path, partition_level := <current>, row_group_size := <current>,
page_index := <current>, target := NULL, block_mb := NULL)` rewrites a dataset with one file per
partition and keeps its metadata; given layout options re-lay it out, `target` writes the copy to
a new location, `block_mb` writes that copy in blocks of partitions (tables larger than memory) (see [docs/write-guide.md](docs/write-guide.md#compact-a-dataset-change-its-layout)).

`expire_snapshots(path, retain_last := 2, older_than := NULL, orphan_age_hours := 24, dry_run := false)`
drops old Iceberg snapshots and deletes the files only they used (see
[docs/write-guide.md](docs/write-guide.md#clean-up-old-snapshots-iceberg)).

`query_cell_datasets([path, ...], ...)` (or `query_cell_dataset([path, ...], ...)`) queries several
datasets over one area and joins them per cell (same parameters as `query_cell_dataset`, plus `fill_nulls`).
Datasets at different levels give rows at the finest level (or `downscale_level`): a coarser
dataset joins through each cell's ancestor, COUNT/TOTAL split over the descendants and other
semantics copied (`downscale_rule := 'copy' | 'split'`). Without period parameters every time
cube reads its own latest period (stored `default_period`, else the latest) and the datasets join
on the cell alone: one row per cell, the period of each cube in `<table>__period`
(`time_join := 'latest'`, since 0.4.1). With period parameters time cubes join on equal labels
(`time_join := 'exact'`), or ASOF across period types with `time_join := 'asof'`. See
[docs/query-examples.md](docs/query-examples.md#datasets-at-different-levels).

Instead of an area, `query_cell_dataset` / `query_cell_datasets` take `cells := [packed_id, ...]`
(rows in list order) or `v1_gids := [...]` (one row per v1 gid with `v1_gid` and `v1_split`;
COUNT/TOTAL divided among the gids sharing a v2 cell). Lists of hundreds of thousands of cells
work; pass them as a prepared-statement parameter. See
[docs/query-examples.md](docs/query-examples.md#cell-lists-cells-and-v1_gids).

Planned reads of Iceberg data fetch the data files up to `GEOSQUARE_V2_WHOLE_FILE_BYTES`
(default 1 MiB, 0 off) whole (up to `GEOSQUARE_V2_WHOLE_FILE_WIDE_BYTES`, 16 MiB, for wide
reads on DuckDB before 2.0) and the footers of larger ones, in parallel
(`GEOSQUARE_V2_PREFETCH_THREADS`, default 16), into DuckDB's external file cache before the
query runs, and return area rows sorted by `packed_id` (see
[remote reads](docs/query-examples.md#remote-reads)).

`write_cell_dataset(..., embed_manifest := false)` leaves the manifest out of the footers of a
new Iceberg table (default `true`); `space_aggregation` / `space_weight` are stored for manifest
1.0 datasets and time cubes too (in `dataset_info`), and `update_cell_metadata` takes
`space_aggregation`, `space_weight`, `time_aggregation` (time cubes; `sum` is allowed for
MEASUREMENT) and `default_period` (the period a time-cube read without period returns; see
[docs/time-cube.md](docs/time-cube.md#default-period)).

`read_cell_dataset` / `query_cell_dataset` take `rollup_level := L` for one row per level-L
ancestor cell (1 km = 9, 10 km = 7), each value column aggregated by its manifest
`aggregation_rule` and weighted by `coverage_ratio`; `rollup_rule` overrides the rule. See
[docs/query-examples.md](docs/query-examples.md#aggregates-and-roll-ups).

`read_cell_dataset` / `query_cell_dataset` take `with_geometry := 'wkt' | 'geojson'` (and
`geometry_crs := 'EPSG:4326'` (default) `| 'grid'`) to add each cell's outline as a
`cell_geometry` column; the domain comes from the dataset, so no `domain_code` is needed.
For polygon queries, `allow_candidate_crs := false` is the default. Pass `true` only for
technical candidate CRS use.

`read_cell_dataset` / `query_cell_dataset` accept `domain_code` and `level` for tables
without a cell manifest. `query_cell_dataset` reads only the `gid_prefix` folders that the
area touches, and for Iceberg only the data files of the area's partitions (see above).

Newest Iceberg metadata: `metadata/version-hint.text` when present, else the three
highest-numbered `*.metadata.json` files ranked by `last-updated-ms`. Writes update the
version hint, so `iceberg_scan('<table dir>')` also sees the newest snapshot.

## 0.4.0: storage layout

New tables get the "p5r128k" layout: partition level 5 (100 km; a level-12 table has one or two
files per 100 km) with 131,072 rows per row group, for every dataset type (static tables, time
cubes, cubes with vintages, roll-ups). Existing tables keep theirs (the 0.3.0 production tables
were written with explicit `partition_level := 7, row_group_size := 8192`).

| | 0.3.0 | 0.4.0 |
|---|---|---|
| partition level of a new table | 5 (refused for tables of level 4 and coarser) | 5 (100 km); tables of level 5 or coarser: `level - 1` (level 1: 1) |
| row group size of a new table | 8192 | 131,072 |
| append / upsert / overwrite / compaction of an existing table | partition level kept (Iceberg), row group 8192 unless passed on every call | partition level and row group size kept (stored in `dataset_info.row_group_size`; 8192 for tables written before 0.4.0) |
| re-layout | `mode := 'overwrite'` with new options (metadata passed again) | `compact_cell_dataset(path, partition_level := ..., row_group_size := ..., page_index := ..., target := ..., block_mb := ...)`: in place or into a new location (in blocks for large Iceberg tables), all metadata kept |
| page index | not written | opt-in `page_index := true` (DuckDB 2.0.1+), stored with the table |
| read filter on `packed_id` | one min..max range | up to 32 ranges split at the largest gaps (`GEOSQUARE_V2_KEY_RANGES`, 1 = old behaviour) |

Explicit options still write any layout (`partition_level := 7, row_group_size := 8192` is the
0.3.0 "p7" layout). Details: [docs/write-guide.md](docs/write-guide.md#storage-layout-partition-level-row-group-size-page-index).

Compatibility: files are plain Parquet in either case. A table 0.4.0 writes with default options
is read by 0.3.0 (and DuckDB 1.4 to 2.0) with the same rows (`tests/test_compat_published.py`:
90 existing calls identical against the published 0.3.0; `tests/test_layout.py` reads 0.4.0
tables, including a page-index table, with the 0.3.0 build). 0.3.0 ignores
`dataset_info.row_group_size`: its appends to a 0.4.0 table write 8192-row groups (readable,
only the layout differs) and keep the key. Page-index files are read by every DuckDB version;
only 2.0.1 and later use the index.

Read cost on DuckDB 2.0.1, Jakarta test tables (two 100 km cells of the production
`people_yearly`, `demography_yearly`, `poi_access_monthly` and `hazard`, written from production
rows), bytes and requests from DuckDB's HTTP log of a cold run against a local S3 server
(they matched the in-region benchmark's numbers for p7 and p5r128k to the KB):

| query | p7, 0.3.0 | p5r128k, 0.3.0 | p5r128k, 0.4.0 | p5r128k + `page_index`, 0.4.0 |
|---|---|---|---|---|
| 1 km², 1 column, `people_yearly` | 0.52 MB, 19 req | 0.96 MB, 16 | 0.96 MB, 16 | 0.85 MB, 19 |
| 1 km², 1 column, `hazard` | 0.61 MB, 12 | 0.47 MB, 14 | 0.47 MB, 14 | 0.17 MB, 15 |
| 25 km², all columns, `hazard` | 1.22 MB, 15 | 3.40 MB, 14 | 3.40 MB, 14 | 0.86 MB, 26 |
| insight 1 km² (3 wide tables, 399 columns) | 7.24 MB, 43 | 26.85 MB, 56 | 26.85 MB, 56 | 18.88 MB, 380 |
| roll-up 20 km, `hazard` | 4.20 MB, 38 | 12.70 MB, 24 | 8.73 MB, 22 | 4.03 MB, 53 |
| roll-up 60 km, `hazard` | 25.89 MB, 158 | 45.63 MB, 44 | 36.00 MB, 38 | 24.76 MB, 152 |
| roll-up 60 km, `people_yearly` 30 columns | 37.82 MB, 326 | 20.09 MB, 47 | 18.98 MB, 45 | 17.86 MB, 88 |
| 50,000 v1 gids, 3 tables | 82.52 MB, 644 | 84.56 MB, 139 | 72.52 MB, 127 | 65.76 MB, 216 |
| one cube period, 20 km, `demography_yearly` | 5.74 MB, 38 | 8.17 MB, 28 | 8.17 MB, 28 | 6.37 MB, 80 |

What this means for a new table:

- The range filter (on by default) helps every area that spans two partitions or several
  blocks of one; 8, 32 and 128 ranges read the same bytes on these queries.
- `page_index := true` brings the dense narrow `hazard` table back to p7 bytes for small areas
  and roll-ups, but DuckDB 2.0.1 fetches the pages it needs one request each. On wide tables
  (the 230-column insight read: 380 requests) it costs far more requests than it saves bytes,
  so never there. On `hazard`, from a laptop to S3 ap-southeast-3 (bandwidth about 3 to 5 MB/s,
  high latency; median of 3 cold runs) it was not faster: 1 km² 2.55 s vs 2.56 s, 20 km roll-up
  4.40 s vs 4.99 s, 60 km roll-up 8.84 s vs 13.22 s. It stays opt-in and off; measure in-region
  before turning it on for a narrow table.
- Laptop timings of the range filter (same setting): 60 km `hazard` roll-up 13.26 s -> 8.84 s,
  20 km 5.93 s -> 4.40 s, 60 km `people_yearly` 15.53 s -> 13.74 s; other queries unchanged
  within noise. In-region times were not measured for 0.4.0.
- The wide-table insight read stays the weak point of p5r128k: a 1 km² read still fetches one
  131,072-row column chunk per column. A smaller row group for wide tables (`row_group_size :=
  32768`, stored per table) cut it to 16.11 MB but makes footers about 3.5 times larger (people:
  451 KB to 1,568 KB, poi: 337 KB to 1,208 KB), doubling 1 km² single-column reads (0.96 to 1.96
  MB) and doubling requests of a 60 km roll-up; not the default.
- Tried and not kept: DuckDB's `parquet_metadata_cache` (warm 1 km² and insight reads unchanged
  within noise), smaller data pages (16 KB: fewer bytes than 64 KB but more requests on every
  query).

## 0.3.0: data-lake additions

All opt-in: existing calls return the same rows on existing tables
(`tests/test_compat_published.py`, 90 existing calls against the published 0.2.0 and the 0.1.0
builds).

| Addition | SQL | Docs |
|---|---|---|
| Period types `week` (ISO, `YYYY-Www`) and `quarter` (`YYYY-Qn`) | `period_type := 'week' \| 'quarter'`, labels in `period`, `period_from` / `period_to`, `time_rollup`, `period_valid` / `period_interval` / `period_relation` / `period_rollup` | [time-cube.md](docs/time-cube.md#periods) |
| Valid time as columns | `write_cell_dataset(..., period_bounds := true)`: `period_start`, `period_end` (TIMESTAMP, UTC, end excluded) | [time-cube.md](docs/time-cube.md#valid-time-as-columns-period_bounds) |
| Knowledge time | `write_cell_dataset(..., vintages := true [, vintage_date := DATE])`: `vintage_date`, `ingested_at`, `is_revision`; reads `vintage := 'latest' \| 'all'`, `vintage_as_of := DATE` | [time-cube.md](docs/time-cube.md#vintages-and-as-of-reads) |
| Snapshot tags | `tag_cell_dataset`, `untag_cell_dataset`, `cell_dataset_snapshots`, `snapshot_tag :=` | [write-guide.md](docs/write-guide.md#snapshot-tags-iceberg) |
| Governance on every dataset type, free properties | `owner`, `source_name`, `license`, `share_policy`, `refresh` (+ `quarterly`), `properties := '{"gsq.…": …}'` on `write_cell_dataset` and `update_cell_metadata`; `cell_dataset_info` columns `owner`, `source_name`, `license`, `share_policy`, `refresh`, `properties` (JSON), `period_bounds`, `vintages_kept` | [write-guide.md](docs/write-guide.md#governance-and-table-properties) |

What 0.1.0 and 0.2.0 can do with tables that use them:

| Written with | 0.1.0 / 0.2.0 |
|---|---|
| week or quarter cube | cannot read it (`unknown period_type`) |
| `period_bounds := true` | reads the same rows (bounds as extra columns), except `time_rollup`, which then also groups by the bounds (one row per original period); append refused |
| `vintages := true` | reads every vintage (no vintage is picked); validation fails; append refused |
| tags | read the table as before; any write by them resets the refs (tags lost), their `expire_snapshots` expires tagged snapshots |
| governance / `gsq.*` properties on 1.0, `refresh := 'quarterly'` on 1.1 | read and validate as before; their writes keep them |

Storage cost of the time columns, measured on a production file (`people_yearly`, level 12, 233
columns, 39,995 rows, 5 row groups, the Central Jakarta partition): the five columns
(`period_start`, `period_end`, `vintage_date`, `ingested_at`, `is_revision`) add 5,058 bytes to a
6,839,483-byte file (0.074 %): 1,426 bytes of column data (about 285 per row group) and about
3.6 KB of footer. A 1 km² query (437 cells) reads one row group of 1,316,516 bytes, 287 bytes more.

Other engines: the Iceberg metadata was checked with pyiceberg 0.12 (`tests/test_iceberg_engines.py`)
and Iceberg Java 1.10 (the library behind Trino, Athena and Spark; table loaded by metadata pointer
and scans planned): types and field ids, `refs` with tags, reads by tag, partition and metric
pruning on `packed_id`, `period_start` and `vintage_date`, sort order, schema evolution by
`alter_cell_dataset`. Fixed in 0.3.0: a DOUBLE column added by `alter_cell_dataset` had the default
`0` (an integer), which Iceberg Java refuses (the whole table did not load); it is now `0.0`, and
any later write, metadata update or tag rewrites older schemas the same way.

## Limits

- Iceberg tables have no catalog: a commit refuses to land if another writer moved the
  table head during the write, but there is no lock. Remote writes support `s3://` only
  (MinIO, R2 and other S3-compatible stores through an endpoint).
- Flat/partitioned `overwrite` deletes then writes, so readers can see a partial folder
  during the write; Iceberg overwrite is atomic per snapshot.
- Boundary predicates (operational country boundary) are not in the engine.
- Dataset scans and writes run on internal connections opened at LOAD: 32 by default,
  `GEOSQUARE_V2_CONNECTIONS` (1 to 1024) before LOAD changes it. Each database that loads
  the extension gets its own connections, so several databases in one process stay
  separate (`tests/test_multi_db.py`). Since 0.4.2 they close a second or two after the
  database's last other connection closes, and the database shuts down with them
  (`tests/test_pool_release.py`); before, they kept the database, its memory and its threads
  until the process ended. A program that keeps a database handle with no connection open (C
  API, Node) and connects again later gets an error from the dataset functions: keep one
  connection open, or set `GEOSQUARE_V2_KEEP_CONNECTIONS=1` before LOAD (the old behaviour).
  DuckDB 1.4.0 (no `duckdb_connection_count()`, added in 1.4.1) and DuckDB-Wasm (no threads) keep
  them as before.
- The Wasm build has no native S3 client (writing is for the backend).
- Iceberg: an upsert lists the files it keeps from rewritten manifests again as added files, and
  overwrites and upserts do not write `DELETED` manifest entries for the files they replace; the
  current snapshot reads the same everywhere, but incremental readers (changes between snapshots)
  see those files as new. A column added by `alter_cell_dataset` carries an `initial-default`, a
  format v3 feature in a v2 table: pyiceberg, DuckDB and Iceberg Java 1.10 load and plan it, but
  Iceberg Java's format check (`Schema.checkCompatibility`) rejects a non-null default before v3,
  so an engine that commits through Iceberg Java (Athena or Trino writing to the table) would
  likely be refused (not tested).

## Tests

```zsh
tests/wasm/run.sh                                       # DuckDB-Wasm in headless Chromium vs native
./build.sh
tests/run_versions.sh                                   # spec 2.0 vectors on DuckDB 1.4.0 ... 2.0.0
TESTS="tests/test_vectors.py tests/test_datasets.py tests/test_iceberg_planned.py tests/test_fill_nulls.py tests/test_docs_examples.py tests/test_multi_db.py tests/test_detect.py tests/test_serving.py" tests/run_versions.sh
python tests/test_pool_release.py build/linux_amd64/geosquare_v2.duckdb_extension   # databases shut down after their last connection (0.4.2)
make test_versions                                      # every suite of the list, including the 0.3.0 tests:
# test_period_types, test_period_bounds, test_vintages, test_snapshot_tags, test_governance, test_layout (0.4.0)
# against another build (e.g. the published one for the same DuckDB version): existing calls give the same rows
python tests/test_compat_published.py build/linux_amd64/geosquare_v2.duckdb_extension <other>/geosquare_v2.duckdb_extension
python tests/test_layout.py build/linux_amd64/geosquare_v2.duckdb_extension <other>/geosquare_v2.duckdb_extension   # layout, with reads by the other build
python tests/test_metadata.py build/linux_amd64/geosquare_v2.duckdb_extension   # needs pyiceberg, geosquare_v2
python tests/test_iceberg_metrics.py build/linux_amd64/geosquare_v2.duckdb_extension   # needs pyiceberg
python tests/test_iceberg_engines.py build/linux_amd64/geosquare_v2.duckdb_extension   # needs pyiceberg[pyarrow]
# needs geosquare_v2, shapely, pyiceberg:
python tests/test_polyfill_oracle.py build/linux_amd64/geosquare_v2.duckdb_extension ../geosquare-v2
python tests/test_oracles.py build/linux_amd64/geosquare_v2.duckdb_extension ../geosquare-v2 [pyiceberg table dir]
python tests/test_area_valid_oracle.py build/linux_amd64/geosquare_v2.duckdb_extension ../geosquare-v2   # EQUAL_AREA, make_valid (slow oracle)
# S3 (use an emulator such as moto_server):
S3_TEST_ENDPOINT=127.0.0.1:5555 AWS_ACCESS_KEY_ID=testing AWS_SECRET_ACCESS_KEY=testing python tests/test_s3.py build/linux_amd64/geosquare_v2.duckdb_extension
```

## Bahasa Indonesia

Ekstensi DuckDB untuk grid GeoSquare V2. Pasang dengan `INSTALL geosquare_v2 FROM
'https://geosquare-static.s3.ap-southeast-3.amazonaws.com/geosquare-v2'` (Linux amd64/arm64 dan
DuckDB-Wasm, DuckDB 1.4.0–2.0.0; untuk 1.4.5 unduh file dulu, lihat bagian Install). Satu binary bisa di-load di DuckDB 1.4 sampai 2.0,
dan kode yang sama dibuild untuk DuckDB-Wasm (browser) lewat `build_wasm.sh`.
Nama fungsi mengikuti `geosquare-v2`. Fungsi dataset bisa membaca dan menulis folder flat,
folder berpartisi `gid_prefix`, dan tabel Iceberg (metadata terbaru dipakai otomatis).
Contoh query lengkap untuk flat, partitioned, dan Iceberg (polygon, bbox, garis, titik,
roll-up ke 1 km/10 km, join, penulisan, snapshot, S3/HTTP, pemilihan level partisi) ada di
[docs/query-examples.md](docs/query-examples.md); semua contohnya dijalankan oleh tes.
Panduan membuat dan mengubah dataset (create, insert, update/upsert, delete, ubah kolom dan
partisi) untuk ketiga layout ada di [docs/write-guide.md](docs/write-guide.md).
Time cube (`cell_time_values`, satu baris per sel dan periode) untuk ketiga layout: tulis
dengan `period_type`, baca dengan `period`, `period_from` / `period_to` dan `time_rollup`;
Iceberg dan partitioned hanya membaca file yang periodenya masuk rentang. Lihat
[docs/time-cube.md](docs/time-cube.md).
Compact set (`cell_compact_set`), rollup kelas `majority_weighted`, agregasi fitur geometri ke
sel menurut semantics, batas negara operasional (COVERS_POINT, CENTROID_COVERED, INTERSECTS,
MIN_COVERAGE), Crosswalk 1.0, `time_values` untuk query apa pun, dan compact extent manifest
1.1 ada di [docs/sets-boundaries-crosswalks.md](docs/sets-boundaries-crosswalks.md); semuanya
dicocokkan sel per sel dengan rujukan Python oleh `tests/test_parity_oracles.py`.
Skrip siap pakai untuk backend Node, frontend (DuckDB-Wasm) dan Python ada di
[examples/](examples/README.md).
Beberapa nama fungsi berbeda dari binding Python/Wasm karena bentrok dengan DuckDB (`encode` → `canonical_to_gid`,
`decode` → `gid_to_canonical`, `unpack` → `packed_to_gid` / `unpack_int64`, `version` → `geosquare_engine_version`);
daftarnya di bagian "Names compared with the Python and Wasm bindings".
Batasan dan cara uji ada di bagian Limits dan Tests di atas.

### 0.4.2

Database yang memuat ekstensi kini ditutup setelah koneksi terakhirnya ditutup. Sebelumnya
koneksi internal (dibuka saat LOAD) menahan database sampai proses selesai, jadi setiap
connect / LOAD / close meninggalkan data, memori dan thread-nya (program yang membuka database
per kota menumpuk memori sampai kehabisan). Sekarang koneksi internal ditutup satu-dua detik
setelah tidak ada koneksi lain. Program yang menyimpan handle database tanpa koneksi terbuka lalu
konek lagi nanti (C API, Node) mendapat error: biarkan satu koneksi terbuka, atau set
`GEOSQUARE_V2_KEEP_CONNECTIONS=1` sebelum LOAD (perilaku lama). DuckDB 1.4.0 dan DuckDB-Wasm tetap
seperti dulu (perbaikan ini butuh DuckDB 1.4.1+). Hasil query tidak berubah.

### 0.4.1

Beberapa dataset dalam satu `query_cell_dataset([...])` tanpa parameter periode kini digabung per
sel saja: setiap time cube membaca periode terbarunya sendiri (atau `default_period` yang
disimpan), hasilnya satu baris per sel, periode tiap cube di kolom `<tabel>__period`
(`time_join := 'latest'`, default bila tidak ada `period`, `period_from`, `period_to`,
`time_rollup`). Dengan parameter periode perilakunya sama seperti 0.4.0 (`'exact'`); perilaku lama
tanpa periode tetap bisa dengan `time_join := 'exact'`.

### 0.4.0

Tabel baru memakai layout "p5r128k": level partisi 5 (100 km; untuk dataset level 5 atau lebih
kasar: `level - 1`) dan 131.072 baris per row group. Tabel lama
mempertahankan layoutnya saat append, upsert, overwrite dan compaction (ukuran row group disimpan
di `dataset_info.row_group_size`; 8192 untuk tabel dari sebelum 0.4.0). Ubah layout dengan
`compact_cell_dataset(path, partition_level := ..., row_group_size := ..., target := ...)`: di
tempat atau ke lokasi baru, semua metadata (termasuk aturan roll-up tersimpan) ikut.
`page_index := true` (DuckDB 2.0.1+) untuk tabel sempit seperti `hazard`. Pembacaan memfilter
`packed_id` dengan sampai 32 rentang. Build 0.3.0 membaca tabel 0.4.0 dengan baris yang sama.
Lihat bagian "0.4.0" di atas.

### 0.3.0

Tipe periode baru `week` (minggu ISO, `YYYY-Www`) dan `quarter` (`YYYY-Qn`); kolom waktu berlaku
`period_start` / `period_end` (`period_bounds := true`); vintage dengan `vintage_date`,
`ingested_at`, `is_revision` (`vintages := true`) dan pembacaan as-of (`vintage_as_of := DATE`);
tag snapshot Iceberg (`tag_cell_dataset`, `untag_cell_dataset`, `cell_dataset_snapshots`,
`snapshot_tag :=`); governance (`owner`, `source_name`, `license`, `share_policy`, `refresh`)
untuk semua jenis dataset dan properti bebas `gsq.*`. Semuanya opsional: panggilan lama memberi
baris yang sama. Build 0.1.0 / 0.2.0 tidak bisa membaca cube week/quarter, tidak memilih vintage,
dan menghapus tag bila menulis ke tabel bertag. Lihat bagian "0.3.0" di atas.

### expire_snapshots: default retain_last sekarang 2

Default `retain_last` sekarang 2, sebelumnya 1. Jadi snapshot terbaru dan satu snapshot
sebelumnya tetap disimpan. Untuk hanya menyimpan snapshot terbaru, tulis `retain_last := 1`.
