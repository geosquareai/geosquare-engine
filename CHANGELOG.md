# Changelog

## 0.4.0 (DuckDB extension `geosquare_v2`)

Published 2026-12-01 to `https://geosquare-static.s3.ap-southeast-3.amazonaws.com/geosquare-v2`
(DuckDB 1.4.0 to 2.0.1, all native and Wasm platforms). Details and measurements: `bindings/duckdb/README.md`, section "0.4.0:
storage layout".

### Changed

- New tables get the "p5r128k" layout: partition level 5 (100 km) and 131,072 rows per row group
  (was 8192), for every dataset type; datasets of level 5 or coarser are partitioned at
  `level - 1` (level 1: 1; 0.3.0 refused level 4 and coarser without `partition_level`).
  Explicit `partition_level` / `row_group_size` still write any layout.
- Appends, upserts, overwrites and compaction keep the layout of an existing table: the row group
  size is stored in `dataset_info.row_group_size` (tables written before 0.4.0 keep 8192), and an
  overwrite of a partitioned folder keeps its `gid_prefix` level.
- Reads filter `packed_id` with up to 32 ranges split at the largest gaps instead of one
  min..max range (`GEOSQUARE_V2_KEY_RANGES`; 1 restores the old filter). Same rows; fewer row
  groups read when an area spans two partitions.

### Added

- `compact_cell_dataset(..., row_group_size, page_index, target)`: re-layout in place, or into a
  new location keeping all metadata (manifest, column rules, stored roll-up rules, governance,
  `gsq.*` properties, `embed_manifest`, time cube settings, vintages, default period).
  `block_mb` (Iceberg, with `target`) writes the copy in blocks of whole partitions, so a table
  larger than memory can be re-laid out. Compaction also keeps a manifest 1.1 compact extent (it
  was dropped before).
- `write_cell_dataset(..., page_index := true)`: Parquet page index with 64 KB data pages
  (DuckDB 2.0.1+), stored with the table; meant for narrow tables such as `hazard`.

### Compatibility

- Tables written by 0.4.0 with default options are read by 0.3.0 with the same rows; 0.3.0
  appends to them write 8192-row groups.

## 0.3.0 (Python package `geosquare-engine`)

Tag: `py-v0.3.0`. Requires Python 3.11 to 3.14, same as 0.2.0.

### Added

- pandas accessor `gsq` for GID columns and Series. Import once with
  `import geosquare_engine.pandas_gsq`, then use `df.gsq.parent(...)`.
  Covers parent, ring, level and geometry conversion.
- Polars accessor `gsq` with the same methods. Import once with
  `import geosquare_engine.polars_gsq`.
- pandas and Polars stay optional. The package has no new hard dependencies.

### Changed

- The core crate reads profile 2.1.0 datasets (written by geosquare-v2 1.0.0)
  with their own datum rule. This is internal to the Rust core. The Python GID
  functions give the same results as 0.2.0 for the current profile.

### Not in this release

These ship in other packages or later releases, not in the Python wheel:

- The `gsq` command line tool (`cli/`).
- The DuckDB extension (`bindings/duckdb/`).
- The npm WebAssembly package and deck.gl layer (`bindings/wasm/`).
