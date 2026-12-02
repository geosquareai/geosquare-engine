"""Several datasets without period parameters: `time_join := 'latest'` (the default then). Every
time cube reads its own default period (stored `default_period`, else its latest) and the
datasets join on the cell alone, one row per cell, each cube's period in `<table>__period`.
With period parameters the default stays `exact`; `time_join := 'exact'` keeps the old rows.

    python tests/test_time_join_latest.py build/linux_amd64/geosquare_v2.duckdb_extension
"""
import sys, tempfile
import duckdb

ext = sys.argv[1]
d = tempfile.mkdtemp(prefix="gs_latest_")
c = duckdb.connect(config={"allow_unsigned_extensions": "true"})
c.execute(f"LOAD '{ext}'")
Q = "POLYGON ((106.802 -6.218, 106.806 -6.218, 106.806 -6.214, 106.802 -6.214, 106.802 -6.218))"
rows = lambda sql, *p: c.execute(sql, list(p)).fetchall()
one = lambda sql, *p: c.execute(sql, list(p)).fetchone()


def fails(sql, match):
    try:
        c.execute(sql).fetchall()
    except duckdb.Error as e:
        assert match in str(e), (match, str(e))
        return
    raise AssertionError(f"accepted: {sql}")


RULE = '{"risk": "max"}'
cells = f"polygon_to_cells('ID', '{Q}', 12)"
# yearly cube: 2025 is HIGHER than 2026 everywhere (the latest must still win); 2026 misses some cells
year_src = f"""SELECT packed_id, y AS period, CASE y WHEN '2025' THEN 1000 + packed_id % 7 ELSE packed_id % 7 END::DOUBLE AS people
FROM {cells}, (VALUES ('2025'), ('2026')) t(y) WHERE y = '2025' OR packed_id % 5 <> 0"""
month_src = f"""SELECT packed_id, m AS period, (packed_id % 3 + CAST(right(m, 2) AS INT))::DOUBLE AS shops
FROM {cells}, (VALUES ('2026-01'), ('2026-02'), ('2026-03')) t(m)"""
static_src = f"SELECT packed_id, (packed_id % 11)::DOUBLE / 10 AS risk FROM {cells}"
for layout in ("flat", "iceberg"):
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, period_type := 'year', value_semantics := 'COUNT')",
              [year_src, f"{d}/year_{layout}", layout]).fetchall()
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, period_type := 'month', value_semantics := 'COUNT')",
              [month_src, f"{d}/month_{layout}", layout]).fetchall()
    c.execute("SELECT * FROM write_cell_dataset(?, ?, layout := ?, value_semantics := 'MEASUREMENT')",
              [static_src, f"{d}/static_{layout}", layout]).fetchall()
c.execute(f"CREATE TABLE yt AS {year_src}")
c.execute(f"CREATE TABLE mt AS {month_src}")
c.execute(f"CREATE TABLE st AS {static_src}")
truth = """SELECT packed_to_gid(s.packed_id) AS gid, y.people, m.shops, s.risk
FROM st s LEFT JOIN (SELECT * FROM yt WHERE period = '2026') y USING (packed_id)
LEFT JOIN (SELECT * FROM mt WHERE period = '2026-03') m USING (packed_id) ORDER BY 1"""
want = rows(truth)
want_nofill = [(g, p if p is not None else 0.0, m if m is not None else 0.0, r) for g, p, m, r in want]

for layout in ("flat", "iceberg"):
    paths = f"['{d}/year_{layout}', '{d}/month_{layout}', '{d}/static_{layout}']"
    # default without period parameters: one row per cell, each cube at its latest period
    got = rows(f"SELECT gid, people, shops, risk FROM query_cell_dataset({paths}, geometry := '{Q}') ORDER BY gid")
    assert got == want_nofill, (layout, got[:3], want_nofill[:3])
    got = rows(f"SELECT gid, people, shops, risk FROM query_cell_dataset({paths}, geometry := '{Q}', fill_nulls := false) ORDER BY gid")
    assert got == want, (layout, got[:3], want[:3])
    # explicit 'latest' is the same; query_cell_datasets too
    assert rows(f"SELECT gid, people, shops, risk FROM query_cell_datasets({paths}, geometry := '{Q}', time_join := 'latest') ORDER BY gid") == want_nofill
    # the period each cube took
    cols = [r[0] for r in rows(f"DESCRIBE SELECT * FROM query_cell_dataset({paths}, geometry := '{Q}')")]
    assert "period" not in cols and f"year_{layout}__period" in cols and f"month_{layout}__period" in cols, cols
    assert rows(f"SELECT DISTINCT year_{layout}__period, month_{layout}__period FROM query_cell_dataset({paths}, geometry := '{Q}', fill_nulls := false) WHERE people IS NOT NULL") == [("2026", "2026-03")]
    # a cell without a 2026 value gets NULL, never the higher 2025 value
    assert one(f"SELECT count(*) FROM query_cell_dataset({paths}, geometry := '{Q}') WHERE people >= 1000")[0] == 0
    # roll-up: one row per parent cell
    n_parent = one(f"SELECT count(DISTINCT substr(gid, 1, 9)) FROM polyfill('ID', '{Q}', 12)")[0]
    got = rows(f"SELECT gid, people, shops FROM query_cell_dataset({paths}, geometry := '{Q}', rollup_level := 9, rollup_rule := '{RULE}') ORDER BY gid")
    assert len(got) == len({g for g, _, _ in got}) == n_parent, (layout, got[:3])
    # v1 gids: one row per gid
    got = rows(f"SELECT v1_gid, people, shops, risk FROM query_cell_dataset({paths}, v1_gids := [lonlat_to_v1_gid(106.804, -6.216, 12)])")
    assert len(got) == 1, got

    # with period parameters the default stays 'exact'
    exact = rows(f"SELECT gid, period, people, shops FROM query_cell_dataset({paths}, geometry := '{Q}', period := '2026', time_join := 'exact') ORDER BY ALL")
    assert rows(f"SELECT gid, period, people, shops FROM query_cell_dataset({paths}, geometry := '{Q}', period := '2026') ORDER BY ALL") == exact
    # explicit 'exact' without periods keeps the old rows (each cube's period, equal labels)
    got = rows(f"SELECT period, count(*) FROM query_cell_dataset({paths}, geometry := '{Q}', time_join := 'exact') GROUP BY 1 ORDER BY 1")
    assert [r[0] for r in got] == ["2026", "2026-03"], got
    # 'latest' with a period parameter is refused
    for extra in ("period := '2026'", "period := 'all'", "period_from := '2026'", "time_rollup := 'year'"):
        fails(f"SELECT * FROM query_cell_dataset({paths}, geometry := '{Q}', {extra}, time_join := 'latest')", "time_join := 'latest'")
    fails(f"SELECT * FROM query_cell_dataset({paths}, geometry := '{Q}', time_join := 'nearest')", "'latest', 'exact' or 'asof'")

    # one cube (and a static table): output unchanged, `period` column kept
    one_cube = f"['{d}/year_{layout}', '{d}/static_{layout}']"
    cols = [r[0] for r in rows(f"DESCRIBE SELECT * FROM query_cell_dataset({one_cube}, geometry := '{Q}')")]
    assert "period" in cols and f"year_{layout}__period" not in cols, cols
    assert rows(f"SELECT DISTINCT period FROM query_cell_dataset('{d}/year_{layout}', geometry := '{Q}')") == [("2026",)]

# a stored default_period is the period 'latest' reads
p = f"{d}/year_iceberg"
c.execute("SELECT * FROM update_cell_metadata(?, default_period := '2025')", [p]).fetchall()
got = rows(f"SELECT DISTINCT year_iceberg__period FROM query_cell_dataset(['{p}', '{d}/month_iceberg'], geometry := '{Q}', fill_nulls := false) WHERE people IS NOT NULL")
assert got == [("2025",)], got
assert one(f"SELECT min(people) FROM query_cell_dataset(['{p}', '{d}/month_iceberg'], geometry := '{Q}')")[0] >= 1000
print("time_join latest: ok")
