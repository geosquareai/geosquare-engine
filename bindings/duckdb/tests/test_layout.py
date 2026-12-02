"""Storage layout (0.4.0): defaults of a new dataset, the layout stored with it, re-layout by
compaction (in place or into a new location, keeping every piece of metadata), the opt-in page
index and the packed_id ranges a read filters on.

    python tests/test_layout.py build/linux_amd64/geosquare_v2.duckdb_extension [<older build>]

1. A new dataset written without layout options: partition level 5 (100 km) for every level
   finer than 5 (level 5 and coarser: one level coarser than the dataset), 131,072 rows per row
   group, recorded in dataset_info.row_group_size; static tables and time cubes with vintages;
   explicit options still give any layout (p7 r8192), and a level-7 table keeps level 7.
2. Appends, upserts and compaction keep the stored row group size; a dataset written without the
   key (an older build) keeps 8192; given options re-layout and are stored.
3. compact_cell_dataset(..., target := ...) writes a copy at another layout with the same rows,
   manifest, column rules and units, stored roll-up rules, governance, gsq.* properties,
   embed_manifest, time cube settings (period bounds, vintages, default period); refuses an
   existing target.
4. page_index := true (DuckDB 2.0.1+): files carry the page index, appends keep it; refused on
   a DuckDB that cannot write it.
5. Reads give the same rows with any GEOSQUARE_V2_KEY_RANGES.
With an older build as second argument: a table it wrote keeps 8192-row groups when this build
appends, and it reads tables this build writes with the defaults.
"""
import glob, json, os, subprocess, sys, tempfile
import duckdb

ext = sys.argv[1]
old = sys.argv[2] if len(sys.argv) > 2 else None
d = tempfile.mkdtemp(prefix="gs_layout_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
one = lambda sql, *p: c.execute(sql, list(p)).fetchone()
rows = lambda sql, *p: c.execute(sql, list(p)).fetchall()
page_index_ok = bool(rows("SELECT 1 FROM duckdb_settings() WHERE name = 'parquet_use_page_index'"))

# about 9 x 9 km of level-12 cells in Jakarta
A = "POLYGON ((106.78 -6.24, 106.86 -6.24, 106.86 -6.16, 106.78 -6.16, 106.78 -6.24))"
SRC = f"SELECT packed_id, (packed_id % 97)::DOUBLE AS people, (packed_id % 13)::DOUBLE / 10 AS score FROM polygon_to_cells('ID', '{A}', 12)"
SEM = '{"people": "COUNT", "score": "MEASUREMENT"}'


def info(p):
    return json.loads(one("SELECT dataset_info FROM cell_dataset_info(?)", p)[0])


def parts(p):
    return json.loads(one("SELECT manifest->'storage'->'partitioning' FROM cell_dataset_info(?)", p)[0])


def max_rg(p):
    return one(f"SELECT max(row_group_num_rows) FROM parquet_metadata('{p}/data/**/*.parquet')")[0]


def fails(sql, match, params=()):
    try:
        c.execute(sql, list(params)).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


# 1. defaults
p = f"{d}/new"
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', value_semantics := '{SEM}')", [SRC, p]).fetchall()
n = one("SELECT count(*) FROM read_cell_dataset(?)", p)[0]
assert parts(p)[-1] == "iceberg:truncate(16777216,packed_id)", parts(p)   # level 5 of a level-12 table
assert info(p)["row_group_size"] == 131072 and "page_index" not in info(p), info(p)
assert max_rg(p) == n < 131072, (max_rg(p), n)   # one row group per file here
for layout in ("partitioned", "flat"):
    q = f"{d}/new_{layout}"
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?)", [SRC, q, layout]).fetchall()
    assert info(q)["row_group_size"] == 131072, (layout, info(q))
    if layout == "partitioned":
        assert parts(q)[-1] == "gid_prefix:5", parts(q)
q = f"{d}/km1"
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', rollup_level := 9, value_semantics := 'COUNT')",
          [f"SELECT packed_id, people FROM ({SRC})", q]).fetchall()
assert one("SELECT level FROM cell_dataset_info(?)", q)[0] == 9 and parts(q)[-1] == "iceberg:truncate(32768,packed_id)", parts(q)  # level 5
assert info(q)["row_group_size"] == 131072
# level 5 and coarser: one level coarser than the dataset (level 5 -> 4)
q5 = f"{d}/km100"
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'partitioned', rollup_level := 5, value_semantics := 'COUNT')",
          [f"SELECT packed_id, people FROM ({SRC})", q5]).fetchall()
assert parts(q5)[-1] == "gid_prefix:4", parts(q5)
# a time cube with vintages, written without layout options: level 5, 131,072 rows
tc = f"{d}/new_cube"
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', period_type := 'year', vintages := true, vintage_date := '2026-01-01', value_semantics := 'COUNT')",
          [f"SELECT packed_id, '2025' AS period, people FROM ({SRC})", tc]).fetchall()
assert "iceberg:truncate(16777216,packed_id)" in parts(tc), parts(tc)
assert info(tc)["row_group_size"] == 131072
p7 = f"{d}/p7"
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', partition_level := 7, row_group_size := 8192, value_semantics := '{SEM}')", [SRC, p7]).fetchall()
assert parts(p7)[-1] == "iceberg:truncate(131072,packed_id)" and info(p7)["row_group_size"] == 8192 and max_rg(p7) <= 8192
# an existing level-7 table keeps level 7 and 8192 rows on append, upsert and compaction
p7a = f"{d}/p7a"
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', partition_level := 7, row_group_size := 8192, value_semantics := '{SEM}')",
          [f"SELECT * FROM ({SRC}) WHERE (packed_id // 64) % 2 = 0", p7a]).fetchall()
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'append')", [f"SELECT * FROM ({SRC}) WHERE (packed_id // 64) % 2 = 1", p7a]).fetchall()
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'upsert')", [f"SELECT packed_id, 1.0 AS people, 2.0 AS score FROM ({SRC}) LIMIT 5", p7a]).fetchall()
c.execute("SELECT * FROM compact_cell_dataset(?)", [p7a]).fetchall()
assert parts(p7a)[-1] == "iceberg:truncate(131072,packed_id)" and info(p7a)["row_group_size"] == 8192, (parts(p7a), info(p7a))
assert one("SELECT count(*) FROM read_cell_dataset(?)", p7a)[0] == n
fails("SELECT * FROM write_cell_dataset('SELECT 1 AS packed_id', '/nowhere', row_group_size := 0)", "row_group_size must be positive")

# 2. appends keep the stored layout; compaction keeps it unless given
big = f"{d}/big"
small = f"SELECT packed_id, people, score FROM ({SRC}) WHERE (packed_id // 64) % 2 = 0"
rest = f"SELECT packed_id, people, score FROM ({SRC}) WHERE (packed_id // 64) % 2 = 1"
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', row_group_size := 2048, value_semantics := '{SEM}')", [small, big]).fetchall()
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'append')", [rest, big]).fetchall()
assert max_rg(big) == 2048 and info(big)["row_group_size"] == 2048, (max_rg(big), info(big))
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'upsert')", [f"SELECT packed_id, 1.0 AS people, 2.0 AS score FROM ({SRC}) LIMIT 5", big]).fetchall()
c.execute("SELECT * FROM compact_cell_dataset(?)", [big]).fetchall()
assert max_rg(big) == 2048 and info(big)["row_group_size"] == 2048
c.execute("SELECT * FROM compact_cell_dataset(?, row_group_size := 4096)", [big]).fetchall()
assert info(big)["row_group_size"] == 4096 and parts(big)[-1] == "iceberg:truncate(16777216,packed_id)"
assert one("SELECT count(*) FROM read_cell_dataset(?)", big)[0] == n
# a dataset without the key (written before 0.4.0) keeps 8192 rows per group
leg = f"{d}/legacy"
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'partitioned', partition_level := 7, value_semantics := '{SEM}')", [small, leg]).fetchall()
doc = json.load(open(f"{leg}/dataset_info.json"))
del doc["row_group_size"]
json.dump(doc, open(f"{leg}/dataset_info.json", "w"))
c.execute("SELECT * FROM compact_cell_dataset(?)", [leg]).fetchall()
assert info(leg)["row_group_size"] == 8192 and parts(leg)[-1] == "gid_prefix:7", (info(leg), parts(leg))
# overwrite of a partitioned folder keeps its partition level
c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'partitioned', mode := 'overwrite')", [SRC, leg]).fetchall()
assert parts(leg)[-1] == "gid_prefix:7" and info(leg)["row_group_size"] == 8192

# 3. re-layout into a new location keeps every piece of metadata
src = f"{d}/src"
c.execute(f"""SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', partition_level := 7, row_group_size := 8192,
  value_semantics := '{SEM}', units := '{{"people": "persons", "score": "index"}}', column_descriptions := '{{"people": "People"}}',
  space_aggregation := '{{"score": "weighted_mean"}}', space_weight := '{{"score": "people"}}', title := 'T', description := 'D',
  data_period := '2025', data_version := 'v3', owner := 'team', license := 'S0', share_policy := 'k_anon_only', refresh := 'yearly',
  properties := '{{"gsq.card_version": "3"}}', embed_manifest := false, source := '{{"format": "parquet", "source_dataset": "s3://x/y"}}',
  notes := 'n')""", [SRC, src]).fetchall()
for k, (pl, rg) in {"to_p5": (5, 131072), "to_p6": (6, 32768)}.items():
    t = f"{d}/{k}"
    r = one(f"SELECT * FROM compact_cell_dataset(?, target := ?, partition_level := {pl}, row_group_size := {rg})", src, t)
    assert r[0] == "iceberg" and int(r[3]) == n, r
    cols = "title, description, data_period, data_version, source, coverage, provenance->>'notes', level, owner, license, share_policy, refresh, properties"
    a, b = one(f"SELECT {cols} FROM cell_dataset_info(?)", src), one(f"SELECT {cols} FROM cell_dataset_info(?)", t)
    assert a == b, (a, b)
    assert rows("SELECT * FROM cell_dataset_columns(?) ORDER BY 1", src) == rows("SELECT * FROM cell_dataset_columns(?) ORDER BY 1", t)
    ia, ib = info(src), info(t)
    assert ib["row_group_size"] == rg and ia["row_group_size"] == 8192
    assert ia["columns"] == ib["columns"] and ib["columns"]["score"]["space_aggregation"] == "weighted_mean", ib["columns"]
    assert ia["governance"] == ib["governance"]
    ma, mb = (json.loads(one("SELECT manifest FROM cell_dataset_info(?)", x)[0]) for x in (src, t))
    assert ma["value_fields"] == mb["value_fields"] and ma["source"] == mb["source"]
    meta = json.loads(open(sorted(glob.glob(f"{t}/metadata/*.metadata.json"))[-1]).read())
    assert meta["properties"]["geosquare.embed-manifest"] == "false" and meta["properties"]["gsq.card_version"] == "3"
    assert one("SELECT count(*), sum(people), sum(score) FROM read_cell_dataset(?)", t) == one("SELECT count(*), sum(people), sum(score) FROM read_cell_dataset(?)", src)
    # the stored roll-up rule applies without query parameters
    r1 = rows("SELECT gid, people, round(score, 9) FROM read_cell_dataset(?, rollup_level := 9) ORDER BY 1", src)
    assert r1 == rows("SELECT gid, people, round(score, 9) FROM read_cell_dataset(?, rollup_level := 9) ORDER BY 1", t) and r1
    assert parts(t)[-1] == f"iceberg:truncate({ {5: 16777216, 6: 4194304}[pl] },packed_id)", parts(t)
# in blocks (tables larger than memory): same rows and metadata, one file per partition
BIG = "POLYGON ((106.60 -6.40, 106.95 -6.40, 106.95 -6.05, 106.60 -6.05, 106.60 -6.40))"
bsrc, blk = f"{d}/big_src", f"{d}/big_blocks"
c.execute(f"""SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', partition_level := 7, row_group_size := 8192,
  value_semantics := '{SEM}', space_aggregation := '{{"score": "weighted_mean"}}', space_weight := '{{"score": "people"}}',
  owner := 'team', properties := '{{"gsq.card_version": "3"}}')""",
          [f"SELECT packed_id, (packed_id % 97)::DOUBLE AS people, random() AS score FROM polygon_to_cells('ID', '{BIG}', 12, max_candidate_limit := 1000000)", bsrc]).fetchall()
c.execute("SELECT * FROM compact_cell_dataset(?, target := ?, block_mb := 1)", [bsrc, blk]).fetchall()
c.execute("LOAD iceberg")
nblocks = one(f"SELECT count(*) FROM iceberg_snapshots('{blk}')")[0]
assert nblocks > 1, nblocks
assert one(f"SELECT {cols} FROM cell_dataset_info(?)", blk) == one(f"SELECT {cols} FROM cell_dataset_info(?)", bsrc)
assert info(blk)["columns"] == info(bsrc)["columns"] and info(blk)["row_group_size"] == 8192 and info(blk)["governance"] == {"owner": "team"}
q = "SELECT count(*), sum(people), sum(score), min(packed_id), max(packed_id) FROM read_cell_dataset(?)"
assert one(q, blk) == one(q, bsrc)
assert len(glob.glob(f"{blk}/data/*/*.parquet")) == one("SELECT count(DISTINCT left(gid, 7)) FROM read_cell_dataset(?)", bsrc)[0]
fails("SELECT * FROM compact_cell_dataset(?, block_mb := 1)", "block_mb is for compacting an Iceberg table into a target", (src,))
fails("SELECT * FROM compact_cell_dataset(?, target := ?)", "already exists", (src, f"{d}/to_p5"))
fails("SELECT * FROM compact_cell_dataset(?, target := ?)", "target is the dataset itself", (src, src))
# folders too
fsrc, ft = f"{d}/fsrc", f"{d}/fsrc_p5"
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'partitioned', partition_level := 7, value_semantics := '{SEM}', space_aggregation := '{{\"score\": \"max\"}}', properties := '{{\"gsq.a\": \"1\"}}')", [SRC, fsrc]).fetchall()
c.execute("SELECT * FROM compact_cell_dataset(?, target := ?, partition_level := 5)", [fsrc, ft]).fetchall()
assert parts(ft)[-1] == "gid_prefix:5" and info(ft)["columns"]["score"]["space_aggregation"] == "max" and info(ft)["properties"] == {"gsq.a": "1"}
# a time cube with period bounds, vintages and a default period
cube, cube2 = f"{d}/cube", f"{d}/cube2"
CUBE = f"""SELECT packed_id, p.period, (packed_id % 11)::DOUBLE + p.i AS rain, DATE '2026-02-01' AS vintage_date
FROM polygon_to_cells('ID', 'POLYGON ((106.60 -6.40, 106.95 -6.40, 106.95 -6.05, 106.60 -6.05, 106.60 -6.40))', 12, max_candidate_limit := 1000000),
  (VALUES ('2025-01', 0), ('2025-02', 1), ('2025-03', 2)) p(period, i)"""
c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', partition_level := 7, period_type := 'month', value_semantics := 'MEASUREMENT', time_aggregation := 'sum', period_bounds := true, vintages := true, default_period := '2025-02')", [CUBE, cube]).fetchall()
c.execute("SELECT * FROM compact_cell_dataset(?, target := ?, partition_level := 5)", [cube, cube2]).fetchall()
k = "period_type, period_start, period_end, default_period, period_bounds, vintages_kept"
assert one(f"SELECT {k} FROM cell_dataset_info(?)", cube) == one(f"SELECT {k} FROM cell_dataset_info(?)", cube2), one(f"SELECT {k} FROM cell_dataset_info(?)", cube2)
q = "SELECT count(*), sum(rain), min(period), max(ingested_at), count(*) FILTER (WHERE is_revision) FROM read_cell_dataset(?, period := 'all', vintage := 'all')"
assert one(q, cube) == one(q, cube2)
cube3 = f"{d}/cube_blocks"
c.execute("SELECT * FROM compact_cell_dataset(?, target := ?, block_mb := 1)", [cube, cube3]).fetchall()
assert one(f"SELECT {k} FROM cell_dataset_info(?)", cube) == one(f"SELECT {k} FROM cell_dataset_info(?)", cube3)
assert one(q, cube) == one(q, cube3)
assert one(f"SELECT count(*) FROM iceberg_snapshots('{cube3}')")[0] > 1
assert one("SELECT DISTINCT period FROM read_cell_dataset(?)", cube2)[0] == "2025-02"

# 4. page index (opt-in, DuckDB 2.0.1+)
pi = f"{d}/pi"
if page_index_ok:
    c.execute(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', page_index := true, row_group_size := 20480, value_semantics := '{SEM}')", [small, pi]).fetchall()
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'append')", [rest, pi]).fetchall()
    assert info(pi)["page_index"] is True
    with_index = one(f"SELECT count(DISTINCT file_name) FILTER (WHERE offset_index_offset IS NOT NULL), count(DISTINCT file_name) FROM parquet_metadata('{pi}/data/**/*.parquet')")
    assert with_index[0] == with_index[1] == 2, with_index
    c.execute("SELECT * FROM compact_cell_dataset(?, target := ?)", [pi, f"{d}/pi_kept"]).fetchall()
    assert info(f"{d}/pi_kept")["page_index"] is True
    c.execute("SELECT * FROM compact_cell_dataset(?, page_index := false)", [pi]).fetchall()
    assert "page_index" not in info(pi)
else:
    fails(f"SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', page_index := true)", "needs DuckDB 2.0.1", (small, pi))

# 5. the same rows with any number of key ranges
B = "POLYGON ((106.79 -6.23, 106.85 -6.23, 106.85 -6.17, 106.79 -6.17, 106.79 -6.23))"
res = {}
ids = [r[0] for r in rows(f"SELECT packed_id FROM ({SRC}) WHERE (packed_id // 64) % 5 = 0")]
for kr in ("1", "2", "32", "1000"):
    os.environ["GEOSQUARE_V2_KEY_RANGES"] = kr
    res[kr] = (rows(f"SELECT gid, people FROM query_cell_dataset('{src}', geometry := '{B}') ORDER BY 1"),
               rows(f"SELECT gid, round(people, 6) FROM query_cell_dataset('{src}', geometry := '{B}', rollup_level := 9) ORDER BY 1"),
               rows(f"SELECT packed_id, people FROM query_cell_dataset('{fsrc}', cells := ?) ORDER BY 1", ids))
os.environ.pop("GEOSQUARE_V2_KEY_RANGES")
for kr, v in res.items():
    for i in range(3):
        assert v[i] == res["1"][i], (kr, i, len(v[i]), len(res["1"][i]), [a for a, b in zip(v[i], res["1"][i]) if a != b][:3])
assert all(len(x) > 0 for x in res["1"]), [len(x) for x in res["1"]]

# older build: its table keeps 8192-row groups; it reads what this build writes
if old:
    o = f"{d}/old"
    code = f"""import duckdb, sys
c = duckdb.connect(config={{"allow_unsigned_extensions": "true"}}); c.execute("LOAD '{old}'")
if sys.argv[1] == 'write':
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', value_semantics := ?)", [{small!r}, {o!r}, {SEM!r}]).fetchall()
else:
    print(c.execute("SELECT count(*), sum(people) FROM read_cell_dataset(?)", [sys.argv[2]]).fetchone())
"""
    subprocess.run([sys.executable, "-c", code, "write"], check=True)
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := 'iceberg', mode := 'append')", [rest, o]).fetchall()
    assert info(o)["row_group_size"] == 8192 and max_rg(o) <= 8192
    for t in (p, big, f"{d}/to_p5", f"{d}/new_partitioned") + ((f"{d}/pi_kept",) if page_index_ok else ()):
        got = subprocess.run([sys.executable, "-c", code, "read", t], check=True, capture_output=True, text=True).stdout.strip()
        assert got == str(one("SELECT count(*), sum(people) FROM read_cell_dataset(?)", t)), (t, got)
print("layout OK", d)
