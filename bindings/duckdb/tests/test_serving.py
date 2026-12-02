"""Serving features, each checked against the SQL it replaces:

1. embed_manifest: Iceberg data files keep the embedded manifest by default; with
   embed_manifest := false they do not (kept by appends and compaction); a table with both kinds
   of files, and tables written by the previous build, read, query, validate and compact.
2. Planned reads: whole-file prefetch gives the same rows as plain reads (HTTP request counts
   with and without), area rows come sorted by packed_id, a prepared query runs twice.
3. cells := [packed ids] and v1_gids := [...]: rows, order, the v1 split, with periods,
   time_rollup, several datasets, fill_nulls, and a 300,000-cell list.
4. Mixed levels: several datasets at the finest level (coarse ones through the ancestor,
   COUNT/TOTAL split, others copied), downscale_level / downscale_rule, a daily 5 km cube with
   a 50 m static table and a yearly cube (time_join := 'asof'; the default exact join is
   unchanged), with cells and v1_gids.
6. default_period of a time cube: write, update, clear, kept by appends, cell_dataset_info
   columns, each cube's own default in a multi-dataset read.
5. Stored parent rules for manifest 1.0 and time cubes (write and update_cell_metadata), used by
   rollup_level without parameters; sum as a stored time_aggregation.

    python tests/test_serving.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import functools, glob, http.server, json, math, os, random, shutil, struct, sys, tempfile, threading
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_serving_")
here = os.path.dirname(os.path.abspath(__file__))
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
version = duckdb.__version__
W = "POLYGON ((106.78 -6.24, 106.84 -6.24, 106.84 -6.18, 106.78 -6.18, 106.78 -6.24))"
Q = "POLYGON ((106.80 -6.225, 106.83 -6.225, 106.83 -6.195, 106.80 -6.195, 106.80 -6.225))"


def q(sql, params=()):
    return c.execute(sql, list(params)).fetchall()


def fails(sql, params=(), match=""):
    try:
        c.execute(sql, list(params)).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


def close(a, b, tol=1e-9):
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, str) or isinstance(b, str):
        return a == b
    return math.isclose(a, b, rel_tol=tol, abs_tol=tol)


def same_rows(got, want, what):
    assert len(got) == len(want), (what, len(got), len(want), got[:3], want[:3])
    for g, w in zip(got, want):
        assert len(g) == len(w) and all(close(x, y) for x, y in zip(g, w)), (what, g, w)


def lit(s):
    return s.replace("'", "''")


def write(src, path, **kw):
    opts = "".join(f", {k} := ?" for k in kw)
    return q(f"SELECT * FROM write_cell_dataset(?, ?{opts})", [src, path, *kw.values()])


SEM = json.dumps({"people": "COUNT", "score": "MEASUREMENT"})
people_src = f"SELECT packed_id, (packed_id % 97)::DOUBLE AS people, (packed_id % 13)::DOUBLE / 10 AS score FROM polygon_to_cells('ID', '{lit(W)}', 12)"
for layout in ("iceberg", "partitioned", "flat"):
    write(people_src, f"{d}/people_{layout}", layout=layout, partition_level=9, value_semantics=SEM,
          **({"embed_manifest": False} if layout == "iceberg" else {}))
P = f"{d}/people_iceberg"

# ---------------------------------------------------------------- 1. embedded manifest
kv = lambda files: q(f"SELECT count(*) FROM parquet_kv_metadata({files}) WHERE decode(key) = 'geosquare.manifest'")[0][0]
nfiles = lambda pattern: len(glob.glob(pattern))
assert kv(f"'{P}/data/*/*.parquet'") == 0  # opted out
assert kv(f"'{d}/people_partitioned/data/*/*.parquet'") == nfiles(f"{d}/people_partitioned/data/*/*.parquet") > 1
assert kv(f"'{d}/people_flat/data/*.parquet'") == 1
fails("SELECT * FROM write_cell_dataset(?, ?, layout := 'flat', embed_manifest := false)", [people_src, f"{d}/nope"], "Iceberg")
# default: embedded, as before; an append to an opted-out table stays opted out unless it says so
half = lambda cond: f"SELECT * FROM ({people_src}) WHERE {cond}"
write(half("packed_id % 3 <> 1"), f"{d}/mixed", layout="iceberg", partition_level=9, value_semantics=SEM)
assert kv(f"'{d}/mixed/data/*/*.parquet'") == nfiles(f"{d}/mixed/data/*/*.parquet") > 0
write(half("packed_id % 3 = 1"), f"{d}/mixed", layout="iceberg", mode="append", embed_manifest=False)
with_kv = kv(f"'{d}/mixed/data/*/*.parquet'")
assert 0 < with_kv < nfiles(f"{d}/mixed/data/*/*.parquet"), "both kinds of files in one table"
same_rows(q(f"SELECT count(*), sum(people), sum(score) FROM read_cell_dataset('{d}/mixed')"),
          q(f"SELECT count(*), sum(people), sum(score) FROM ({people_src})"), "table with both kinds of files")
same_rows(q(f"SELECT packed_id, people, coverage_ratio FROM query_cell_dataset('{d}/mixed', geometry := ?)", [Q]),
          q(f"SELECT packed_id, people, coverage_ratio FROM query_cell_dataset('{P}', geometry := ?)", [Q]), "mixed table area query")
assert all(r[0] for r in q(f"SELECT ok FROM validate_cell_dataset('{d}/mixed')"))
meta = json.loads(open(sorted(glob.glob(f"{d}/mixed/metadata/*.metadata.json"))[-1]).read())
assert meta["properties"]["geosquare.embed-manifest"] == "false"
before_mixed = set(glob.glob(f"{d}/mixed/data/*/*.parquet"))
q(f"SELECT * FROM compact_cell_dataset('{d}/mixed')")  # keeps the table's setting (off)
assert kv("[" + ", ".join(f"'{f}'" for f in sorted(set(glob.glob(f'{d}/mixed/data/*/*.parquet')) - before_mixed)) + "]") == 0


def footer_bytes(path):
    with open(path, "rb") as f:
        f.seek(-8, 2)
        return struct.unpack("<i", f.read(4))[0]


# a wide table like people (228 value columns, a few rows per file): footer with and without
wide_cols = ", ".join(f"(packed_id % {i + 2})::DOUBLE AS people_column_number_{i:03d}" for i in range(228))
wide = f"SELECT packed_id, {wide_cols} FROM polygon_to_cells('ID', 'POLYGON ((106.800 -6.200, 106.8015 -6.200, 106.8015 -6.1985, 106.800 -6.1985, 106.800 -6.200))', 12)"
write(wide, f"{d}/wide_ice", layout="iceberg", partition_level=7, value_semantics="COUNT", column_metrics="key", embed_manifest=False)
write(wide, f"{d}/wide_ice_kv", layout="iceberg", partition_level=7, value_semantics="COUNT", column_metrics="key")
f_ice, f_kv = glob.glob(f"{d}/wide_ice/data/*/*.parquet")[0], glob.glob(f"{d}/wide_ice_kv/data/*/*.parquet")[0]
rows_wide = q(f"SELECT count(*) FROM read_parquet('{f_ice}')")[0][0]
footers = {"embed_manifest false": footer_bytes(f_ice), "embedded (default)": footer_bytes(f_kv)}
manifest_len = len(q(f"SELECT value FROM parquet_kv_metadata('{f_kv}') WHERE decode(key) = 'geosquare.manifest'")[0][0])
assert footers["embedded (default)"] - footers["embed_manifest false"] >= manifest_len * 0.9, (footers, manifest_len)

# Iceberg tables written before (manifest in every footer; tests/data/legacy_kv_iceberg, written
# by the previous build) keep working.
for t in ("cells", "cube"):
    shutil.copytree(f"{here}/data/legacy_kv_iceberg/{t}", f"{d}/legacy_{t}")
L = f"{d}/legacy_cells"
assert kv(f"'{L}/data/*/*.parquet'") == 4
truth = q(f"SELECT count(*), sum(people), sum(hazard) FROM read_parquet('{L}/data/*/*.parquet')")[0]
same_rows(q(f"SELECT count(*), sum(people), sum(hazard) FROM read_cell_dataset('{L}')"), [truth], "legacy read")
LQ = "POLYGON ((106.797 -6.203, 106.803 -6.203, 106.803 -6.197, 106.797 -6.197, 106.797 -6.203))"
want = q(f"SELECT d.packed_id, d.people, k.coverage_ratio FROM read_parquet('{L}/data/*/*.parquet') d JOIN polygon_to_cells('ID', '{LQ}', 12) k USING (packed_id) ORDER BY 1")
same_rows(q(f"SELECT packed_id, people, coverage_ratio FROM query_cell_dataset('{L}', geometry := ?)", [LQ]), want, "legacy area query")
assert all(r[0] for r in q(f"SELECT ok FROM validate_cell_dataset('{L}')")), q(f"SELECT * FROM validate_cell_dataset('{L}')")
assert q(f"SELECT count(*) FROM cell_dataset_stats('{L}')")[0][0] > 0
assert q(f"SELECT count(*), sum(rain) FROM read_cell_dataset('{d}/legacy_cube', period := 'all')")[0][0] == 2 * truth[0]
same_rows(q(f"SELECT count(*), sum(legacy_cells__people) FROM query_cell_datasets(['{L}', '{P}'], geometry := ?)", [LQ]),
          q(f"SELECT count(*), sum(people) FROM (SELECT packed_id FROM polygon_to_cells('ID', '{LQ}', 12)) k JOIN read_parquet('{L}/data/*/*.parquet') USING (packed_id)"), "legacy multi")
before = set(glob.glob(f"{L}/data/*/*.parquet"))
q(f"SELECT * FROM compact_cell_dataset('{L}')")
same_rows(q(f"SELECT count(*), sum(people), sum(hazard) FROM read_cell_dataset('{L}')"), [truth], "legacy compacted")
new_files = sorted(set(glob.glob(f"{L}/data/*/*.parquet")) - before)
assert new_files and kv("[" + ", ".join(f"'{f}'" for f in new_files) + "]") == len(new_files), "compaction keeps the embedded manifest (default)"

# ---------------------------------------------------------------- 2. planned reads
area = q(f"SELECT packed_id FROM query_cell_dataset('{P}', geometry := ?)", [Q])
assert [r[0] for r in area] == sorted(r[0] for r in area) and len(area) > 100
c.execute(f"PREPARE twice AS SELECT count(*), sum(people) FROM query_cell_dataset('{P}', cells := $1)")
pick = [r[0] for r in area[::7]]
lst = "[" + ", ".join(map(str, pick)) + "]::BIGINT[]"
first, second = q(f"EXECUTE twice({lst})"), q(f"EXECUTE twice({lst})")
assert first == second and first[0][0] == len(pick), (first, second)

# Over HTTP: the same rows with whole-file prefetch (default) and without; with it every
# planned data file is fetched in one GET.
requests = []


class Handler(http.server.SimpleHTTPRequestHandler):
    """Static files with byte ranges (like S3 or a CDN); every request is recorded."""

    def log_message(self, *a):
        pass

    def log_request(self, code="-", size="-"):
        requests.append((self.command, self.path, self.headers.get("Range")))

    def end_headers(self):
        self.send_header("Accept-Ranges", "bytes")
        super().end_headers()

    def do_GET(self):
        rng = self.headers.get("Range")
        path = self.translate_path(self.path)
        if not rng or not os.path.isfile(path):
            return super().do_GET()
        data = open(path, "rb").read()
        a, b = rng.split("=", 1)[1].split("-")
        a, b = int(a), min(int(b) if b else len(data) - 1, len(data) - 1)
        self.send_response(206)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Range", f"bytes {a}-{b}/{len(data)}")
        self.send_header("Content-Length", str(b - a + 1))
        self.end_headers()
        self.wfile.write(data[a:b + 1])


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=d))
threading.Thread(target=server.serve_forever, daemon=True).start()
url = f"http://127.0.0.1:{server.server_address[1]}/people_iceberg"
HQ = f"SELECT count(*), sum(people), sum(score), sum(coverage_ratio) FROM query_cell_dataset('{url}', geometry := '{Q}')"
results = {}
for label, limit in (("plain", "0"), ("prefetch", str(1 << 20))):
    os.environ["GEOSQUARE_V2_WHOLE_FILE_BYTES"] = limit
    cc = duckdb.connect(config={"allow_unsigned_extensions": "true"})
    cc.execute(f"LOAD '{ext}'")
    requests.clear()
    results[label] = cc.execute(HQ).fetchall()
    data = [r for r in requests if r[1].endswith(".parquet") and r[0] == "GET"]
    whole = {r[1] for r in data if r[2] is None or (r[2].startswith("bytes=0-") and
             int(r[2].split("-")[1] or 0) + 1 >= os.path.getsize(os.path.join(d, r[1].lstrip("/"))))}
    results[label + "_gets"] = (len(data), len(whole))
    cc.close()
os.environ.pop("GEOSQUARE_V2_WHOLE_FILE_BYTES")
same_rows(results["plain"], results["prefetch"], "prefetch changes nothing")
same_rows(results["plain"], q(f"SELECT count(*), sum(people), sum(score), sum(coverage_ratio) FROM query_cell_dataset('{P}', geometry := '{Q}')"), "http = local")
files_q = len(q(f"SELECT DISTINCT left(gid, 9) FROM query_cell_dataset('{P}', geometry := '{Q}')"))
external_cache = version >= "1.3"
if external_cache:
    # every planned file is fetched whole (request counts on real S3: see the benchmark notes)
    assert results["prefetch_gets"][1] == files_q, (results, files_q)
server.shutdown()

# ---------------------------------------------------------------- 3. cell lists
allpk = [r[0] for r in q(f"SELECT packed_id FROM read_cell_dataset('{P}') ORDER BY packed_id")]
rnd = random.Random(7)
pick = rnd.sample(allpk, 400)
outside = [r[0] for r in q("SELECT packed_id FROM polygon_to_cells('ID', 'POLYGON ((107.0 -6.5, 107.002 -6.5, 107.002 -6.498, 107.0 -6.498, 107.0 -6.5))', 12) LIMIT 5")]
cells = pick[:200] + outside + pick[:20] + pick[200:]  # duplicates and cells without data
want = q(f"""WITH l AS (SELECT u.pk, min(u.i) AS i FROM (SELECT unnest($1) AS pk, generate_subscripts($1, 1) AS i) u GROUP BY 1)
             SELECT d.packed_id, d.gid, d.people, d.score FROM l JOIN read_cell_dataset('{P}') d ON d.packed_id = l.pk ORDER BY l.i""", [cells])
for layout in ("iceberg", "partitioned", "flat"):
    got = q(f"SELECT packed_id, gid, people, score FROM query_cell_dataset('{d}/people_{layout}', cells := ?)", [cells])
    same_rows(got, want, f"cells {layout}")
# the dataset's columns, nothing added (no coverage for a cell list)
assert [r[0] for r in q(f"SELECT column_name FROM (DESCRIBE SELECT * FROM query_cell_dataset('{P}', cells := ?))", [cells[:3]])] == \
    [r[0] for r in q(f"SELECT column_name FROM (DESCRIBE SELECT * FROM read_cell_dataset('{P}'))")]
fails(f"SELECT * FROM query_cell_dataset('{P}', cells := ?)", [[pick[0], q("SELECT pack('ID', left(packed_to_gid(?), 9))", [pick[0]])[0][0]]], "level")
fails(f"SELECT * FROM query_cell_dataset('{P}', cells := ?, geometry := ?)", [pick[:2], Q], "one of")
fails(f"SELECT * FROM query_cell_dataset('{P}', cells := ?)", [[q("SELECT pack('MY', 'H3T4T')")[0][0]]], "domain")
assert q(f"SELECT count(*) FROM query_cell_dataset('{P}', cells := [])")[0][0] == 0
# rollup of a cell list (no coverage: every listed cell counts fully)
same_rows(q(f"SELECT gid, people, cell_count FROM query_cell_dataset('{P}', cells := ?, rollup_level := 9, rollup_rule := '{{\"score\": \"max\"}}')", [cells]),
          q(f"SELECT left(gid, 9), sum(people), count(*) FROM read_cell_dataset('{P}') WHERE list_contains($1, packed_id) GROUP BY 1 ORDER BY 1", [cells]), "cells rollup")

# a long list (the caller batches at 50,000; 300,000 must work too)
big = [r[0] for r in q("SELECT packed_id FROM polygon_to_cells('ID', 'POLYGON ((106.5 -6.6, 107.1 -6.6, 107.1 -6.0, 106.5 -6.0, 106.5 -6.6))', 12, max_candidate_limit := 2000000) LIMIT 300000")]
assert len(big) == 300000
got = q(f"SELECT count(*), sum(people) FROM query_cell_dataset('{P}', cells := ?)", [big])
same_rows(got, q(f"SELECT count(*), sum(people) FROM read_cell_dataset('{P}') d SEMI JOIN (SELECT unnest($1) AS packed_id) l USING (packed_id)", [big]), "300k cells")

# v1 gids: the v2 cell holding each centre; COUNT split over the gids sharing a v2 cell
pts = q(f"SELECT lonlat_to_v1_gid(106.80 + (i % 40) * 0.0004, -6.22 + (i // 40) * 0.0004, 12) FROM range(800) t(i)")
v1 = [r[0] for r in pts]
v1 = v1 + v1[:10] + ["{}".format(q("SELECT lonlat_to_v1_gid(106.95, -6.10, 12)")[0][0])]  # duplicates, a gid outside the data
V1_ORACLE = f"""WITH l AS (SELECT u.g, min(u.i) AS i FROM (SELECT unnest($1) AS g, generate_subscripts($1, 1) AS i) u GROUP BY 1),
  m AS (SELECT g, i, v1_gid_to_cell('ID', g, 12).packed_id AS pk FROM l),
  n AS (SELECT pk, count(*) AS n FROM m GROUP BY 1)
SELECT m.g, m.pk, d.people / n.n, d.score, n.n FROM m JOIN n USING (pk) LEFT JOIN read_cell_dataset('{P}') d ON d.packed_id = m.pk ORDER BY m.i"""
want = q(V1_ORACLE, [v1])
assert max(r[4] for r in want) > 1, "some v1 gids share a v2 cell"
assert any(r[2] is None for r in want), "a gid without data keeps its row"
got = q(f"SELECT v1_gid, packed_id, people, score, v1_split FROM query_cell_dataset('{P}', v1_gids := ?)", [v1])
same_rows(got, want, "v1 gids")
cols = [r[0] for r in q(f"SELECT column_name FROM (DESCRIBE SELECT * FROM query_cell_dataset('{P}', v1_gids := ?))", [v1[:2]])]
assert cols[0] == "v1_gid" and cols[-1] == "v1_split", cols
fails(f"SELECT * FROM query_cell_dataset('{P}', v1_gids := ?)", [[q("SELECT lonlat_to_v1_gid(106.8, -6.2, 9)")[0][0]]], "coarser")
fails(f"SELECT * FROM query_cell_dataset('{P}', v1_gids := ?, rollup_level := 9)", [v1[:3]], "v1_gids")

# ---------------------------------------------------------------- 4. levels and time
# hazard at 1 km (level 9): MEASUREMENT hazard and a COUNT pop9
haz_src = f"SELECT left(gid, 9) AS gid, max(score) * 2 AS hazard, sum(people) AS pop9 FROM read_cell_dataset('{P}') GROUP BY 1"
write(haz_src, f"{d}/hazard9", layout="iceberg", partition_level=7, domain_code="ID",
      value_semantics=json.dumps({"hazard": "MEASUREMENT", "pop9": "COUNT"}))
H = f"{d}/hazard9"
n_desc = q("SELECT round(pow(cell_side_m(9) / cell_side_m(12), 2))")[0][0]
assert n_desc == 400
want = q(f"""SELECT k.packed_id, coalesce(p.people, 0), coalesce(h.hazard, 0), coalesce(h.pop9 / 400, 0), k.coverage_ratio
  FROM polygon_to_cells('ID', '{Q}', 12) k
  LEFT JOIN read_cell_dataset('{P}') p ON p.packed_id = k.packed_id
  LEFT JOIN read_cell_dataset('{H}') h ON h.gid = left(k.gid, 9)
  WHERE p.packed_id IS NOT NULL OR h.gid IS NOT NULL ORDER BY 1""")
got = q(f"SELECT packed_id, people, hazard, pop9, coverage_ratio FROM query_cell_datasets(['{P}', '{H}'], geometry := ?)", [Q])
same_rows(got, want, "mixed levels at the finest level")
got = q(f"SELECT packed_id, pop9 FROM query_cell_datasets(['{P}', '{H}'], geometry := ?, downscale_rule := '{{\"pop9\": \"copy\"}}')", [Q])
same_rows(got, [(r[0], r[3] * 400) for r in want], "downscale_rule copy")
# one coarse dataset asked at 50 m
got = q(f"SELECT packed_id, gid, x_idx, hazard, pop9, coverage_ratio FROM query_cell_dataset('{H}', geometry := ?, downscale_level := 12)", [Q])
same_rows(got, q(f"""SELECT k.packed_id, k.gid, k.x_idx, h.hazard, h.pop9 / 400, k.coverage_ratio FROM polygon_to_cells('ID', '{Q}', 12) k
  JOIN read_cell_dataset('{H}') h ON h.gid = left(k.gid, 9) ORDER BY 1"""), "downscale_level")
for layout in ("partitioned", "flat"):
    write(haz_src, f"{d}/hazard9_{layout}", layout=layout, partition_level=7, domain_code="ID",
          value_semantics=json.dumps({"hazard": "MEASUREMENT", "pop9": "COUNT"}))
    same_rows(q(f"SELECT packed_id, gid, x_idx, hazard, pop9, coverage_ratio FROM query_cell_dataset('{d}/hazard9_{layout}', geometry := ?, downscale_level := 12)", [Q]), got, f"downscale {layout}")
# cells at 50 m on the 1 km dataset: the rows follow the cells' level
same_rows(q(f"SELECT packed_id, hazard FROM query_cell_dataset('{H}', cells := ?)", [pick[:50]]),
          q(f"SELECT l.pk, h.hazard FROM (SELECT unnest($1) AS pk, generate_subscripts($1, 1) AS i) l JOIN read_cell_dataset('{H}') h ON h.gid = left(packed_to_gid(l.pk), 9) ORDER BY l.i", [pick[:50]]), "cells on a coarse dataset")
fails(f"SELECT * FROM query_cell_dataset('{P}', geometry := ?, downscale_level := 9)", [Q], "rollup_level")
# rollup after downscaling gives the dataset back (COUNT split then summed)
same_rows(q(f"SELECT gid, pop9 FROM query_cell_dataset('{H}', bbox := [106.79, -6.23, 106.83, -6.19], downscale_level := 12, rollup_level := 9, rollup_rule := '{{\"hazard\": \"max\"}}') WHERE coverage_ratio = 1"),
          q(f"SELECT gid, pop9 FROM query_cell_dataset('{H}', bbox := [106.79, -6.23, 106.83, -6.19]) WHERE coverage_ratio = 1 ORDER BY 1"), "downscale then rollup")

# time: rain per day at 5 km (level 8), people at 50 m (static), a yearly cube at 50 m
days = 7  # 2025-12-28 .. 2026-01-03
rain_src = f"""SELECT left(gid, 8) AS gid, p.period, (hash(left(gid, 8)) % 50)::DOUBLE / 10 + p.i AS rain_mm
  FROM (SELECT DISTINCT gid FROM read_cell_dataset('{P}')) g,
       (SELECT strftime(DATE '2025-12-28' + INTERVAL (i) DAY, '%Y-%m-%d') AS period, i FROM range({days}) t(i)) p GROUP BY ALL"""
write(rain_src, f"{d}/rain8", layout="iceberg", partition_level=6, domain_code="ID", period_type="day",
      value_semantics="MEASUREMENT", time_aggregation="sum", space_aggregation="weighted_mean", space_weight="area")
year_src = f"""SELECT packed_id, y.period, people * y.f AS pop_y FROM read_cell_dataset('{P}'),
  (VALUES ('2024', 1.0), ('2025', 2.0)) y(period, f)"""
write(year_src, f"{d}/pop_year", layout="iceberg", partition_level=9, period_type="year", value_semantics="COUNT")
R, Y = f"{d}/rain8", f"{d}/pop_year"
TQ = "POLYGON ((106.805 -6.215, 106.815 -6.215, 106.815 -6.205, 106.805 -6.205, 106.805 -6.215))"


def time_oracle(day_from, day_to, years):
    return q(f"""WITH k AS (SELECT packed_id, gid FROM polygon_to_cells('ID', '{TQ}', 12)),
      r AS (SELECT gid, period, rain_mm FROM read_cell_dataset('{R}', period := 'all') WHERE period >= '{day_from}' AND period < '{day_to}'),
      y AS (SELECT packed_id, period, pop_y FROM read_cell_dataset('{Y}', period := 'all') WHERE period IN ({years}))
      SELECT k.packed_id, r.period, r.rain_mm, coalesce(p.people, 0),
        coalesce((SELECT y.pop_y FROM y WHERE y.packed_id = k.packed_id AND y.period <= r.period ORDER BY y.period DESC LIMIT 1), 0)
      FROM k JOIN r ON r.gid = left(k.gid, 8) LEFT JOIN read_cell_dataset('{P}') p ON p.packed_id = k.packed_id
      ORDER BY 1, 2""")


T3 = f"['{R}', '{P}', '{Y}']"
got = q(f"SELECT packed_id, period, rain_mm, people, pop_y FROM query_cell_datasets({T3}, geometry := ?, period_from := '2025-12-30', period_to := '2026-01-02', time_join := 'asof')", [TQ])
same_rows(got, time_oracle("2025-12-30", "2026-01-02", "'2025'"), "daily 5 km + static 50 m + yearly (range)")
# defaults: the latest day of rain, the latest year of pop_year (2025, ASOF for a 2026 day)
got = q(f"SELECT packed_id, period, rain_mm, people, pop_y FROM query_cell_datasets({T3}, geometry := ?, time_join := 'asof')", [TQ])
same_rows(got, time_oracle("2026-01-03", "2026-01-04", "'2025'"), "latest periods")
# the default without period parameters (time_join := 'latest', 0.4.1): each cube its latest period,
# joined on the cell alone -> one row per cell, the same values as the ASOF join of the latest periods
got = q(f"SELECT packed_id, rain8__period, rain_mm, people, pop_y, pop_year__period FROM query_cell_datasets({T3}, geometry := ?) ORDER BY 1", [TQ])
assert {(r[1], r[5]) for r in got} == {("2026-01-03", "2025")}, {(r[1], r[5]) for r in got}
same_rows([(r[0], r[2], r[3], r[4]) for r in got],
          [(r[0], r[2], r[3], r[4]) for r in time_oracle("2026-01-03", "2026-01-04", "'2025'")], "latest join")
# time_join := 'exact' without periods (the 0.4.0 default): labels never equal -> own rows
got = q(f"SELECT period, count(*), count(rain_mm), count(pop_y) FILTER (WHERE pop_y > 0) FROM query_cell_datasets({T3}, geometry := ?, fill_nulls := false, time_join := 'exact') GROUP BY 1 ORDER BY 1", [TQ])
assert [r[0] for r in got] == ["2025", "2026-01-03"] and got[0][2] == 0 and got[1][3] == 0, got
fails(f"SELECT * FROM query_cell_datasets({T3}, geometry := ?, period := '2026-01-01')", [TQ], "finer")
# a monthly roll-up: rain summed in time (stored time_aggregation sum)
got = q(f"SELECT packed_id, period, rain_mm FROM query_cell_datasets({T3}, geometry := ?, period := 'all', time_rollup := 'month', time_join := 'asof')", [TQ])
want = q(f"""SELECT k.packed_id, left(r.period, 7), sum(r.rain_mm) FROM polygon_to_cells('ID', '{TQ}', 12) k
  JOIN read_cell_dataset('{R}', period := 'all') r ON r.gid = left(k.gid, 8) GROUP BY 1, 2 ORDER BY 1, 2""")
same_rows(got, want, "monthly sum of rain")
# the same with cells and v1 gids
kcells = [r[0] for r in q(f"SELECT packed_id FROM polygon_to_cells('ID', '{TQ}', 12)")]
got = q(f"SELECT packed_id, period, rain_mm, people, pop_y FROM query_cell_datasets({T3}, cells := ?, period_from := '2025-12-30', period_to := '2026-01-02', time_join := 'asof')", [kcells])
same_rows(sorted(got), sorted(time_oracle("2025-12-30", "2026-01-02", "'2025'")), "time with cells")
vt = [r[0] for r in q(f"SELECT lonlat_to_v1_gid(106.806 + (i % 15) * 0.0006, -6.214 + (i // 15) * 0.0006, 12) FROM range(225) t(i)")]
got = q(f"SELECT v1_gid, period, rain_mm, people, pop_y, v1_split FROM query_cell_datasets({T3}, v1_gids := ?, period := '2026-01-01', time_join := 'asof')", [vt])
want = q(f"""WITH l AS (SELECT u.g, min(u.i) AS i FROM (SELECT unnest($1) AS g, generate_subscripts($1, 1) AS i) u GROUP BY 1),
  m AS (SELECT g, i, v1_gid_to_cell('ID', g, 12).packed_id AS pk, v1_gid_to_cell('ID', g, 12).gid AS gid FROM l),
  n AS (SELECT pk, count(*) AS n FROM m GROUP BY 1)
  SELECT m.g, r.period, r.rain_mm, coalesce(p.people, 0) / n.n, coalesce(y.pop_y, 0) / n.n, n.n
  FROM m JOIN n USING (pk)
  LEFT JOIN (SELECT * FROM read_cell_dataset('{R}', period := '2026-01-01')) r ON r.gid = left(m.gid, 8)
  LEFT JOIN read_cell_dataset('{P}') p ON p.packed_id = m.pk
  LEFT JOIN read_cell_dataset('{Y}', period := '2025') y ON y.packed_id = m.pk
  ORDER BY m.i""", [vt])
same_rows(got, want, "time with v1 gids")
# fill_nulls := false keeps NULL for cells a dataset lacks
assert q(f"SELECT count(*) FILTER (WHERE people IS NULL) FROM query_cell_datasets(['{H}', '{P}'], cells := ?, fill_nulls := false)", [outside + pick[:5]])[0][0] == 0
assert q(f"SELECT count(*) FILTER (WHERE people IS NULL) FROM query_cell_datasets(['{P}', '{H}'], v1_gids := ?, fill_nulls := false)", [v1])[0][0] >= 1
assert q(f"SELECT count(*) FILTER (WHERE people IS NULL) FROM query_cell_datasets(['{P}', '{H}'], v1_gids := ?)", [v1])[0][0] == 0

# ---------------------------------------------------------------- 5. stored rules
# manifest 1.0 has no key for the rule: it goes to dataset_info, the manifest stays the 1.0 contract
m = json.loads(q(f"SELECT manifest FROM cell_dataset_info('{R}')")[0][0])
assert "space_aggregation" not in m["value_fields"][0] and m["value_fields"][0]["time_aggregation"] == "sum"
info = json.loads(q(f"SELECT dataset_info FROM cell_dataset_info('{R}')")[0][0])
assert info["columns"]["rain_mm"]["space_aggregation"] == "weighted_mean" and info["columns"]["rain_mm"]["space_weight"] == "area"
assert q(f"SELECT time_aggregation FROM cell_dataset_columns('{R}')") == [("sum",)]
# rainfall: mean in space (stored), sum in time (stored), no rule parameters
got = q(f"SELECT gid, rain_mm, cell_count FROM read_cell_dataset('{R}', period := 'all', time_rollup := 'all', rollup_level := 7)")
want = q(f"""SELECT left(gid, 7), sum(s) / count(*), count(*) FROM (SELECT gid, sum(rain_mm) AS s FROM read_cell_dataset('{R}', period := 'all') GROUP BY 1)
  GROUP BY 1 ORDER BY 1""")
same_rows(got, want, "stored rules on a cube")
# without a stored rule a MEASUREMENT still needs one (as before)
fails(f"SELECT * FROM query_cell_dataset('{P}', geometry := ?, rollup_level := 9)", [Q], "space_aggregation")
q(f"SELECT * FROM update_cell_metadata('{P}', space_aggregation := '{{\"score\": \"weighted_mean\"}}', space_weight := '{{\"score\": \"people\"}}')")
got = q(f"SELECT gid, people, score FROM query_cell_dataset('{P}', geometry := ?, rollup_level := 9)", [Q])
same_rows(got, q(f"SELECT gid, people, score FROM query_cell_dataset('{P}', geometry := ?, rollup_level := 9, rollup_rule := '{{\"score\": \"weighted_mean\"}}', space_weight := '{{\"score\": \"people\"}}')", [Q]), "stored rule = parameters")
for layout in ("flat", "partitioned"):
    q(f"SELECT * FROM update_cell_metadata('{d}/people_{layout}', space_aggregation := '{{\"score\": \"max\"}}')")
    same_rows(q(f"SELECT gid, score FROM read_cell_dataset('{d}/people_{layout}', rollup_level := 9)"),
              q(f"SELECT left(gid, 9), max(score) FROM read_cell_dataset('{d}/people_{layout}') GROUP BY 1 ORDER BY 1"), f"stored rule {layout}")
fails(f"SELECT * FROM update_cell_metadata('{P}', space_aggregation := '{{\"people\": \"max\"}}')", match="not allowed")
fails(f"SELECT * FROM update_cell_metadata('{P}', space_aggregation := '{{\"score\": \"weighted_mean\"}}', space_weight := '{{\"score\": \"score\"}}')", match="COUNT or TOTAL")
fails(f"SELECT * FROM update_cell_metadata('{P}', space_aggregation := '{{\"nope\": \"sum\"}}')", match="not a value column")
# written with the data (1.0, no rollup_level) and kept by an overwrite and a compaction
write(people_src, f"{d}/ruled", layout="iceberg", partition_level=9, value_semantics=SEM, space_aggregation='{"score": "min"}')
q(f"SELECT * FROM compact_cell_dataset('{d}/ruled')")
assert json.loads(q(f"SELECT dataset_info FROM cell_dataset_info('{d}/ruled')")[0][0])["columns"]["score"]["space_aggregation"] == "min"
# time_aggregation through update_cell_metadata
q(f"SELECT * FROM update_cell_metadata('{R}', time_aggregation := 'max')")
same_rows(q(f"SELECT gid, rain_mm FROM read_cell_dataset('{R}', period := 'all', time_rollup := 'all')"),
          q(f"SELECT gid, max(rain_mm) FROM read_cell_dataset('{R}', period := 'all') GROUP BY 1 ORDER BY 1"), "updated time_aggregation")
fails(f"SELECT * FROM update_cell_metadata('{P}', time_aggregation := 'sum')", match="time cubes")
fails(f"SELECT * FROM update_cell_metadata('{R}', time_aggregation := 'median')", match="mean, min, max or sum")

# ---------------------------------------------------------------- 6. default_period
info = lambda path: q(f"SELECT default_period, resolved_default_period FROM cell_dataset_info('{path}')")[0]
assert info(R) == (None, "2026-01-03") and info(Y) == (None, "2025") and info(P) == (None, None)
q(f"SELECT * FROM update_cell_metadata('{Y}', default_period := '2024')")
assert info(Y) == ("2024", "2024")
same_rows(q(f"SELECT packed_id, pop_y FROM read_cell_dataset('{Y}')"), q(f"SELECT packed_id, pop_y FROM read_cell_dataset('{Y}', period := '2024') ORDER BY 1"), "stored default")
assert q(f"SELECT count(DISTINCT period) FROM read_cell_dataset('{Y}', period := 'all')") == [(2,)]
assert q(f"SELECT DISTINCT period FROM query_cell_dataset('{Y}', geometry := ?)", [TQ]) == [("2024",)]
# each cube its own default in one call (no period): rain its latest day, pop_year its 2024
assert q(f"SELECT DISTINCT rain8__period, pop_year__period FROM query_cell_datasets(['{R}', '{Y}'], geometry := ?)", [TQ]) == [("2026-01-03", "2024")]
assert [r[0] for r in q(f"SELECT DISTINCT period FROM query_cell_datasets(['{R}', '{Y}'], geometry := ?, time_join := 'exact') ORDER BY 1", [TQ])] == ["2024", "2026-01-03"]
fails(f"SELECT * FROM update_cell_metadata('{Y}', default_period := '2026')", match="outside")
fails(f"SELECT * FROM update_cell_metadata('{Y}', default_period := '2025-01')", match="default_period")
fails(f"SELECT * FROM update_cell_metadata('{P}', default_period := '2025')", match="time cubes")
# appends keep it; compaction keeps it; clearing returns to the latest period
write(f"SELECT packed_id, '2026' AS period, people * 3 AS pop_y FROM read_cell_dataset('{P}')", Y, layout="iceberg", mode="append")
assert info(Y) == ("2024", "2024") and q(f"SELECT period_end FROM cell_dataset_info('{Y}')") == [("2027",)]
q(f"SELECT * FROM compact_cell_dataset('{Y}')")
assert info(Y) == ("2024", "2024")
q(f"SELECT * FROM update_cell_metadata('{Y}', default_period := 'latest')")
assert info(Y) == (None, "2026")
# at write time, on every layout; checked against the written range
for layout in ("flat", "partitioned", "iceberg"):
    write(year_src, f"{d}/year_{layout}", layout=layout, partition_level=9, period_type="year", value_semantics="COUNT", default_period="2024")
    assert info(f"{d}/year_{layout}") == ("2024", "2024")
    assert q(f"SELECT DISTINCT period FROM read_cell_dataset('{d}/year_{layout}')") == [("2024",)]
fails("SELECT * FROM write_cell_dataset(?, ?, layout := 'flat', period_type := 'year', value_semantics := 'COUNT', default_period := '2030')", [year_src, f"{d}/bad"], "outside")
fails("SELECT * FROM write_cell_dataset(?, ?, layout := 'flat', default_period := '2025')", [people_src, f"{d}/bad2"], "time cubes")

print(f"serving OK on duckdb {version}: footer bytes {footers} (manifest {manifest_len} bytes, {rows_wide} rows x 228 columns); "
      f"http GETs (all, whole-file) plain {results['plain_gets']} prefetch {results['prefetch_gets']}", d)
