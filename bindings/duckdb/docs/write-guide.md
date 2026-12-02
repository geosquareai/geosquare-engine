# Writing cell datasets: create, insert, update, delete

How to create a cell dataset and change it later, for flat Parquet, `gid_prefix`-partitioned
Parquet and Iceberg. Every SQL block here runs in `tests/test_docs_examples.py` (paths under
`/data/` point at a temporary folder; blocks starting with `-- not run in tests` need S3).

| Operation | flat / partitioned | Iceberg |
|---|---|---|
| create | `mode := 'create'` (default) | `mode := 'create'` (default) |
| insert new cells | rewrite: old + new, `mode := 'overwrite'` | `mode := 'append'` (refuses cells already in the table) |
| update / upsert cells | rewrite: merged rows, `mode := 'overwrite'` | `mode := 'upsert'`: only the touched partitions are rewritten |
| delete cells | rewrite without them, `mode := 'overwrite'` | rows to keep, `mode := 'overwrite'` |
| add / drop / retype a column | `mode := 'overwrite'` | `alter_cell_dataset` (rename, drop, add: no data rewrite) or `mode := 'overwrite'` |
| overview at a coarser level | `rollup_level := L` | `rollup_level := L` |
| merge files / change the layout, keep metadata | `compact_cell_dataset(path [, partition_level, row_group_size, page_index, target, block_mb])` | same |
| drop old snapshots and their files | - | `expire_snapshots(path, retain_last := N, dry_run := false)` |
| change the partition level | `compact_cell_dataset(path, partition_level := ...)` or `mode := 'overwrite', partition_level := ...` | same (new partition spec) |
| record statistics, parent rules, extent, governance and file hashes (opt-in) | `manifest_version := '1.1'`, see [manifest-1.1.md](manifest-1.1.md) | same |

A dataset holds one row per cell (unique `packed_id`), one domain and one level. The writer
sorts by `packed_id`, adds missing identity columns (`gid`, `x_idx`, `y_idx`), writes 0 for
NULL numeric values (`fill_nulls`), and checks all of this before it writes anything.

Rules of thumb:

- An `overwrite` reads its input completely before it changes anything, so the input may
  be the dataset being overwritten (that is how update and delete work below).
- Iceberg: every write is a new snapshot. Readers see either the old or the new snapshot,
  never a mix, and older snapshots stay readable by their metadata file. Flat/partitioned
  `overwrite` deletes the old files first, so readers can see a partial folder meanwhile;
  write to a new path and switch readers over if that matters.
- Iceberg has no catalog lock: a commit is refused ("changed during the write; retry") when
  another writer committed first. On S3 the version hint is replaced with a conditional
  PUT (If-Match), so of two writers committing at the same moment only one succeeds.
  A refused write leaves unreferenced data files; `expire_snapshots(path, dry_run := false)` removes them later.
- `append` and `overwrite` keep the dataset's metadata (per column by name: unit, semantics,
  aggregation rule, description; and source, coverage, notes, title, period, version).
  Values passed to the write replace them; new columns start without metadata.
- Large inserts into Iceberg: `append` in blocks of whole partitions (for example per 100 km
  or 500 km block of `packed_id`), so a partition is never split across appends.

## Create

```sql
-- the rows to write: packed_id (or gid with domain_code) + any value columns
CREATE TABLE src AS
SELECT packed_id, (packed_id % 97)::DOUBLE AS population, (packed_id % 13)::DOUBLE AS workers
FROM polygon_to_cells('ID',
  'POLYGON ((106.80 -6.22, 106.84 -6.22, 106.84 -6.18, 106.80 -6.18, 106.80 -6.22))', 12);

SELECT * FROM write_cell_dataset('SELECT * FROM src', '/data/w_flat', layout := 'flat',
  value_semantics := 'COUNT', aggregation_rule := 'sum');
SELECT * FROM write_cell_dataset('SELECT * FROM src', '/data/w_part', layout := 'partitioned',
  value_semantics := 'COUNT', aggregation_rule := 'sum');
SELECT * FROM write_cell_dataset('SELECT * FROM src', '/data/w_ice', layout := 'iceberg',
  value_semantics := 'COUNT', aggregation_rule := 'sum');
```

From points (lon/lat) summed per 50 m cell, or from gids:

```sql
CREATE TABLE stores(lon DOUBLE, lat DOUBLE, sales DOUBLE);
INSERT INTO stores VALUES (106.8272, -6.1754, 120), (106.8273, -6.1755, 80), (106.8456, -6.2088, 50);
SELECT * FROM write_cell_dataset(
  'SELECT point_to_cell(''ID'', lon, lat, 12).packed_id AS packed_id, sum(sales) AS sales, count(*) AS stores
   FROM stores GROUP BY 1',
  '/data/w_stores', layout := 'flat', value_semantics := 'COUNT', aggregation_rule := 'sum');

CREATE TABLE src_gid AS SELECT gid, population FROM read_cell_dataset('/data/w_flat');
SELECT * FROM write_cell_dataset(
  'SELECT left(gid, 9) AS gid, sum(population) AS population FROM src_gid GROUP BY 1',
  '/data/w_1km', layout := 'flat', domain_code := 'ID', value_semantics := 'COUNT', aggregation_rule := 'sum');
```

## Insert new cells

Iceberg: append. Only cells that are not in the table yet are accepted.

```sql
CREATE TABLE more AS
SELECT packed_id, 5.0::DOUBLE AS population, 1.0::DOUBLE AS workers
FROM polygon_to_cells('ID',
  'POLYGON ((106.85 -6.22, 106.87 -6.22, 106.87 -6.20, 106.85 -6.20, 106.85 -6.22))', 12);

SELECT * FROM write_cell_dataset('SELECT * FROM more', '/data/w_ice', layout := 'iceberg', mode := 'append');
```

When some of the new cells may already exist, append only the missing ones:

```sql
CREATE TABLE more2 AS
SELECT packed_id, 7.0::DOUBLE AS population, 2.0::DOUBLE AS workers
FROM polygon_to_cells('ID',
  'POLYGON ((106.86 -6.22, 106.88 -6.22, 106.88 -6.20, 106.86 -6.20, 106.86 -6.22))', 12);
SELECT * FROM write_cell_dataset(
  'SELECT m.* FROM more2 m ANTI JOIN read_cell_dataset(''/data/w_ice'') t USING (packed_id)',
  '/data/w_ice', layout := 'iceberg', mode := 'append');
```

Flat / partitioned: rewrite with the old and the new rows.

```sql
SELECT * FROM write_cell_dataset(
  'SELECT packed_id, population, workers FROM read_cell_dataset(''/data/w_part'')
   UNION ALL SELECT * FROM more',
  '/data/w_part', layout := 'partitioned', mode := 'overwrite');
```

## Update or upsert cells

Merge the current rows with the changes (new values win, new cells are added), then
overwrite. Same SQL for every layout; Iceberg makes it one atomic snapshot.

```sql
-- changes: new values for some existing cells and for some new cells
CREATE TABLE changes AS
SELECT packed_id, 1000.0::DOUBLE AS population
FROM polygon_to_cells('ID',
  'POLYGON ((106.83 -6.21, 106.86 -6.21, 106.86 -6.19, 106.83 -6.19, 106.83 -6.21))', 12);

SELECT * FROM write_cell_dataset(
  'SELECT packed_id,
          coalesce(c.population, t.population) AS population,   -- updated column
          t.workers                                             -- untouched column (0 for new cells)
   FROM read_cell_dataset(''/data/w_ice'') t
   FULL JOIN changes c USING (packed_id)',
  '/data/w_ice', layout := 'iceberg', mode := 'overwrite');
```

To update in place without adding cells, use `LEFT JOIN changes` instead of `FULL JOIN`.

Iceberg: `mode := 'upsert'` does the merge itself and rewrites only the partitions the changes
fall in (other files stay as they are), so updating a few areas of a large table is cheap.
The changes need the table's columns; values are cast to the table's numeric types.

```sql
CREATE TABLE fixes AS
SELECT packed_id, 7.0 AS population, 3.0 AS workers
FROM read_cell_dataset('/data/w_ice') LIMIT 20;
SELECT * FROM write_cell_dataset('SELECT * FROM fixes', '/data/w_ice', layout := 'iceberg', mode := 'upsert');
```

## Delete cells

```sql
-- remove the cells inside an area
SELECT * FROM write_cell_dataset(
  'SELECT packed_id, population, workers FROM read_cell_dataset(''/data/w_ice'') t
   ANTI JOIN polygon_to_cells(''ID'', ''POLYGON ((106.80 -6.22, 106.81 -6.22, 106.81 -6.21, 106.80 -6.21, 106.80 -6.22))'', 12) d
   USING (packed_id)',
  '/data/w_ice', layout := 'iceberg', mode := 'overwrite');
```

## Add, drop or change columns

```sql
SELECT * FROM write_cell_dataset(
  'SELECT packed_id, population, workers, population - workers AS non_workers FROM read_cell_dataset(''/data/w_ice'')',
  '/data/w_ice', layout := 'iceberg', mode := 'overwrite',
  value_semantics := 'COUNT', aggregation_rule := 'sum');

-- the history: one row per snapshot
LOAD iceberg;
SELECT sequence_number, snapshot_id FROM iceberg_snapshots('/data/w_ice') ORDER BY sequence_number;
```

Iceberg tables can also rename, drop or add columns without rewriting any data file:
`alter_cell_dataset` writes a new schema with the same field ids, and the files are read by
field id (an added column reads 0 until the data is rewritten). Units, rules and
descriptions follow the renamed column.

```sql
SELECT * FROM alter_cell_dataset('/data/w_ice',
  rename_columns := '{"non_workers": "dependents"}', add_columns := '{"score": "DOUBLE"}');
SELECT "column", unit FROM cell_dataset_columns('/data/w_ice');
SELECT * FROM alter_cell_dataset('/data/w_ice',
  drop_columns := 'score', rename_columns := '{"dependents": "non_workers"}');
```

## Change the partition level

```sql
SELECT * FROM write_cell_dataset('SELECT * EXCLUDE (gid, x_idx, y_idx) FROM read_cell_dataset(''/data/w_part'')',
  '/data/w_part', layout := 'partitioned', mode := 'overwrite', partition_level := 6);
```

## Overview datasets (roll-up)

`rollup_level := L` aggregates the input cells to their level-L ancestors before writing:
one dataset of 1 km (9) or 10 km (7) cells from a 50 m one, for fast overviews of large
areas. Each numeric column is aggregated by its parent rule, `space_aggregation` (one word or
`{column: rule}`), weighted by `space_weight` (a COUNT or TOTAL column, or `area`). The rules
and weights follow spec 2.0, dataset metadata section 4. COUNT and TOTAL columns sum by
default; other semantics need `space_aggregation`. `aggregation_rule` is not used here: it
records how the source became a cell value. An input `coverage_ratio` (from
`query_cell_dataset`) weights the cells and is not written.

```sql
SELECT * FROM write_cell_dataset('SELECT * FROM read_cell_dataset(''/data/w_ice'')',
  '/data/w_ice_1km', layout := 'iceberg', partition_level := 5, rollup_level := 9,
  value_semantics := '{"population": "COUNT", "workers": "COUNT", "non_workers": "COUNT"}',
  space_aggregation := '{"population": "sum", "workers": "sum", "non_workers": "sum"}');
SELECT level, row_count FROM cell_dataset_info('/data/w_ice_1km');
```

## Embedded manifest (Iceberg)

Every data file carries the cell manifest in its Parquet footer under `geosquare.manifest`,
for readers of single files (the geosquare-v2 Python `read_cell_dataset` requires it in flat
folders). An Iceberg table also has it as the table property of the same name, and this
extension, DuckDB `iceberg_scan` and pyiceberg read it from there. In a wide table the embedded
copy is a large part of every small file's footer (38.7 KB of a 78 KB footer for the
228-column people table), so a new Iceberg table can leave it out:

```sql
SELECT * FROM write_cell_dataset('SELECT * FROM src', '/data/w_ice_lean', layout := 'iceberg',
  value_semantics := 'COUNT', embed_manifest := false);
```

The choice is recorded in the table property `geosquare.embed-manifest` (`false`), so appends,
upserts and `compact_cell_dataset` keep it unless they pass `embed_manifest` themselves; a table
can hold files of both kinds, and every reader of the extension (any version) reads both.
Flat and partitioned datasets always embed it (`embed_manifest := false` is refused there).
Default: `true`, as before.

## Parent rules stored with the data

`rollup_level` on a read needs each value column's parent rule (`space_aggregation`) and its
weight (`space_weight`): COUNT and TOTAL sum and DENSITY is area-weighted by default, every
other semantics needs a rule. Manifest 1.1 stores them in its value fields. A manifest 1.0
dataset (and every time cube) stores them in `dataset_info` (`columns.<name>.space_aggregation`
and `space_weight`; the 1.0 manifest contract has no key for them), set at write time or later:

```sql
SELECT * FROM write_cell_dataset('SELECT *, (packed_id % 7)::DOUBLE AS score FROM src', '/data/w_rules',
  layout := 'iceberg',
  value_semantics := '{"population": "COUNT", "workers": "COUNT", "score": "MEASUREMENT"}',
  space_aggregation := '{"score": "weighted_mean"}', space_weight := '{"score": "population"}');

-- no rule parameters needed any more
SELECT gid, population, score FROM read_cell_dataset('/data/w_rules', rollup_level := 9) LIMIT 3;

-- change it later (no data rewrite)
SELECT * FROM update_cell_metadata('/data/w_rules', space_aggregation := '{"score": "max"}');
SELECT dataset_info->'columns'->'score' FROM cell_dataset_info('/data/w_rules');
```

Rules are checked against the semantics (the table under "Parent rules" in
[manifest-1.1.md](manifest-1.1.md)); a weight must be `area` or a COUNT / TOTAL column. A rule
given in the query (`rollup_rule`, `space_weight`) still wins. Without `rollup_level` at write
time `space_aggregation` used to be refused for 1.0; with `rollup_level` it is used for the
write-time roll-up and stored too. Older builds read these datasets but do not see the stored
rules.

## Storage layout (partition level, row group size, page index)

Since 0.4.0 a new dataset written without layout options gets the "p5r128k" layout (the 0.3.0 production tables were written with `partition_level := 7, row_group_size := 8192`, "p7"):

| Option | New dataset (default) | Existing dataset (append, upsert, overwrite, compaction) |
|---|---|---|
| `partition_level` | 5 (100 km) for every dataset finer than level 5 (static tables, time cubes, cubes with vintages, roll-ups); a dataset of level 5 or coarser is partitioned one level coarser than itself (`level - 1`; level 1: 1), so a partition always holds more than one cell. Before 0.4.0: 5, refused for datasets of level 4 and coarser | kept: Iceberg keeps its partition spec, a partitioned folder its `gid_prefix` level |
| `row_group_size` | 131,072 rows (before 0.4.0: 8192) | kept: the value stored in `dataset_info.row_group_size`; 8192 for a dataset written before 0.4.0 (no stored value) |
| `page_index` | false | kept: `dataset_info.page_index` |

Given options always win, so any layout can still be written (`partition_level := 7,
row_group_size := 8192` is the 0.3.0 "p7" layout); a write stores the row group size and page
index it used in `dataset_info` (`cell_dataset_info(path).dataset_info`), so later appends,
upserts and compactions keep them. DuckDB rounds row groups up to a multiple of 2048 rows.

`page_index := true` writes the Parquet page index (column and offset index) with 64 KB data
pages. DuckDB 2.0.1 and later (`parquet_use_page_index`, on by default) then read only the
pages of a row group a query needs; older DuckDB versions, the 0.3.0 build and other engines
read such files as before. Writing it needs DuckDB 2.0.1 (refused on older versions; an append
from an older DuckDB to a table that stores it writes files without it). It cuts bytes on narrow, dense
tables (`hazard`: a 1 km² read fetches 0.17 MB instead of 0.47 MB, a 20 km roll-up 4.0 MB instead
of 8.7 MB), but DuckDB 2.0.1 fetches each page with its own request: on wide tables hundreds for a
230-column read, so leave it off there; on `hazard` it was not faster from a laptop, so measure
in-region before using it.
See the README, "0.4.0: storage layout", for the measurements.

## Compact a dataset, change its layout

`compact_cell_dataset(path, partition_level := <current>, row_group_size := <current>,
page_index := <current>)` rewrites a dataset in place with one sorted file per partition,
merging the files many appends left, and keeps all its metadata. Each given layout option
re-lays the dataset out and is stored (later appends keep it). The whole dataset is staged in
memory, as for any write. Iceberg: one new snapshot; the old files stay until
`expire_snapshots`.

```sql
SELECT * FROM compact_cell_dataset('/data/w_ice');
SELECT * FROM compact_cell_dataset('/data/w_part', partition_level := 6);
SELECT * FROM expire_snapshots('/data/w_ice', dry_run := false);
```

`target := path` writes the compacted copy to a new location instead and leaves the source as
it is (refused when something is at the target). The copy keeps the rows (NULLs stay NULL,
`ingested_at` of vintages is kept) and the metadata: manifest (value fields with semantics,
units and rules, source, coverage, notes, manifest version, governance), dataset_info (title,
description, period, version, column descriptions, stored roll-up rules `space_aggregation` /
`space_weight`, governance of 1.0 datasets), `gsq.*` properties, `embed_manifest`, time cube
settings (period type, chunking, range, `default_period`, `period_bounds`, vintages) and a 1.1
compact extent. It is a new table: one snapshot, no history and no tags. Use it to move an
existing table to the new layout while readers keep the old one, then switch the readers:

```sql
SELECT * FROM compact_cell_dataset('/data/w_rules', target := '/data/w_rules_p5',
  partition_level := 5, row_group_size := 131072);
SELECT dataset_info->'columns'->'score', dataset_info->'row_group_size'
FROM cell_dataset_info('/data/w_rules_p5');
```

Every write stages its rows in DuckDB (spilling to `temp_directory` when they exceed
`memory_limit`). For an Iceberg table larger than that, `block_mb := N` (with `target`) writes the
copy in blocks of whole target partitions, about N MB of source files each: the first block
creates the table with the source's metadata, the others append to it (one snapshot per block;
each target partition is still one file). Production tables: `block_mb := 2000` keeps a block
to a few 100 km partitions.

```sql
SELECT * FROM compact_cell_dataset('/data/w_rules', target := '/data/w_rules_p5b',
  partition_level := 5, row_group_size := 131072, block_mb := 64);
```

A copy made with `write_cell_dataset('SELECT * FROM read_cell_dataset(...)', new_path, ...)`
is a new dataset: it keeps only the metadata passed to that call (the stored roll-up rules, for
example, are lost unless `space_aggregation` / `space_weight` are passed again).

## Clean up old snapshots (Iceberg)

Every write keeps the previous snapshots and their files, so a table rewritten often grows.
`expire_snapshots` keeps the current snapshot and the last `retain_last` ones (and any newer
than `older_than`). The default `retain_last` is 2, so the current snapshot and the one before
it stay. It writes new metadata without the others, and deletes the files only they used. Files no metadata refers to (left by a failed or running write) are deleted only when
older than `orphan_age_hours` (default 24), so a write in progress is safe. Dry run is the
default: the call only reports what it would delete. Pass `dry_run := false` to delete. Older
snapshots are no longer readable after a real run. Tagged snapshots (below) are never expired:
they are kept, with their files, in addition to the `retain_last` newest snapshots, which are
counted by time whether tagged or not.

```sql
SELECT * FROM expire_snapshots('/data/w_ice');
SELECT * FROM expire_snapshots('/data/w_ice', retain_last := 2, dry_run := false);
SELECT count(*) FROM iceberg_snapshots('/data/w_ice');
```

## Snapshot tags (Iceberg)

A delivery or a release names the exact snapshot it used: `tag_cell_dataset(path, tag :=
'release-2026-11', snapshot_id := NULL)` tags a snapshot (the current one by default) with a
standard Iceberg tag (`refs` in the table metadata, type `tag`), which Trino, Athena, Spark and
pyiceberg also see. A tag does not move: tagging another snapshot with a name in use is refused
(tagging the same snapshot again is accepted); `untag_cell_dataset(path, tag := ...)` removes it.
Reads take `snapshot_tag := '...'` (any ref name, `main` is the current snapshot) instead of
`snapshot_id` / `as_of`. Writes, `update_cell_metadata`, `alter_cell_dataset` and
`compact_cell_dataset` keep the tags; `expire_snapshots` never removes a tagged snapshot.
`cell_dataset_snapshots(path)` lists the snapshots, oldest first: `snapshot_id`, `committed_at`
(TIMESTAMP, UTC), `operation`, `total_records`, `added_records`, `parent_snapshot_id`,
`is_current` and `tags`.

Builds 0.1.0 and 0.2.0 do not know tags: a write by them resets the table's refs to `main` (the
tags are lost) and their `expire_snapshots` expires tagged snapshots. Write and expire tagged
tables with 0.3.0 or later.

```sql
SELECT * FROM tag_cell_dataset('/data/w_ice', tag := 'release-2026-11');
SELECT snapshot_id, operation, total_records, is_current, tags FROM cell_dataset_snapshots('/data/w_ice');
SELECT count(*) FROM read_cell_dataset('/data/w_ice', snapshot_tag := 'release-2026-11');
SELECT * FROM untag_cell_dataset('/data/w_ice', tag := 'release-2026-11');
```

## Governance and table properties

`owner`, `source_name`, `license`, `share_policy` (`internal`, `k_anon_only`, `public`) and
`refresh` (`once`, `daily`, `weekly`, `monthly`, `quarterly`, `yearly`, `irregular`) are stored on
every dataset type, at write time or later with `update_cell_metadata`: in the manifest's
`governance` block for manifest 1.1, in `dataset_info.governance` for manifest 1.0 datasets and
time cubes (the 1.0 contract has no place for them). Only given values are stored for 1.0 (no
defaults); 1.1 defaults to `internal` and `once`. `cell_dataset_info` shows them as columns.

Free table properties go under the `gsq.` prefix: `properties := '{"gsq.card_version": "3",
"gsq.licence_code": "S0"}'` on `write_cell_dataset` or `update_cell_metadata` writes Iceberg
table properties (folders: `dataset_info.properties`); other keys are refused, numbers and
booleans are stored as text, and `null` removes a property. `cell_dataset_info` returns them as
the JSON column `properties`. Writes, compaction and older builds keep both.

```sql
SELECT * FROM update_cell_metadata('/data/w_ice', owner := 'data team', license := 'S0',
  share_policy := 'k_anon_only', refresh := 'quarterly',
  properties := '{"gsq.card_version": "3", "gsq.licence_code": "S0"}');
SELECT owner, license, share_policy, refresh, properties->>'gsq.card_version' FROM cell_dataset_info('/data/w_ice');
```

## From a raster (GeoTIFF / COG)

`read_raster(path, bbox := [min_lon, min_lat, max_lon, max_lat])` returns the valid pixels of
a tiled single-band GeoTIFF in EPSG:4326 whose centre is inside the box (`lon`, `lat` of the pixel centre,
`value`; nodata skipped). Only the tiles the box touches are read, with range requests on
S3, so a multi-GB COG is sampled by area. The mean of the pixels whose centre lies in a cell
is the method the hazard tables use.

Clip to the area of interest first. Some exports (for example Google Earth Engine) hold values near 0
outside the area, not NoData. The box keeps only pixels inside it. A non-rectangular area needs a filter
on the cell list too. Shortcut: no polygon clip in SQL yet, use the box or a cell list; upgrade when a
polygon-shaped area is needed.

Mean of the pixels per cell, as the hazard tables are built:

```sql
-- not run in tests: needs a COG on S3
SELECT * FROM write_cell_dataset(
  'SELECT point_to_cell(''ID'', lon, lat, 12).packed_id AS packed_id, avg(value) AS hazard_flood
   FROM read_raster(''s3://geosquare-data/apps-data/raster/hazard/hazard_flood_cog.tif'',
                    bbox := [106.6, -6.4, 107.1, -6.0])
   GROUP BY 1',
  's3://bucket/prefix/flood_jakarta', layout := 'iceberg', aggregation_rule := 'mean');
```

For a whole country, loop over boxes (e.g. per 1 degree) and `append` each, or use
`mode := 'upsert'`. Supported: classic TIFF and BigTIFF, tiled, uncompressed or Deflate,
predictor 1/2/3, 8-64 bit integers and 32/64 bit floats; `max_pixels` (default 200 million)
guards against huge boxes.

## Time cubes

Values per cell and period (hourly, daily, weekly, monthly, quarterly, yearly) are written with
`period_type` and a `period` column; append and upsert are keyed on (cell, period), or (cell,
period, vintage_date) for cubes that keep vintages. `period_bounds := true` adds `period_start` /
`period_end`. See [time-cube.md](time-cube.md).

## Check what was written

```sql
SELECT count(*) AS cells, count(DISTINCT packed_id) AS unique_cells,
       sum(population) AS population, count(*) FILTER (WHERE population IS NULL) AS nulls
FROM read_cell_dataset('/data/w_ice');
SELECT value_fields FROM read_json('/data/w_flat/manifest.json');
```

## S3

```sql
-- not run in tests: the same calls with an s3:// path. DuckDB needs an S3 secret; the
-- extension uploads the data files in parallel and writes the metadata last.
CREATE SECRET (TYPE s3, PROVIDER credential_chain, REGION 'ap-southeast-3');
SELECT * FROM write_cell_dataset('SELECT * FROM src', 's3://bucket/prefix/my_dataset',
  layout := 'iceberg', value_semantics := 'COUNT', aggregation_rule := 'sum');
SELECT * FROM write_cell_dataset('SELECT * FROM more', 's3://bucket/prefix/my_dataset',
  layout := 'iceberg', mode := 'append');
```

From code, the same through the wrappers in [../examples](../examples/README.md):
`gs.write(query, path, { layout, mode, partitionLevel, ... })` (Node) or
`gs.write(query, path, layout=..., mode=...)` (Python).
